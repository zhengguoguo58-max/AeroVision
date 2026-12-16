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
import hashlib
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
from ..commands import MUTATING, POINTER, VERB_ALIASES, Command, Rejected, parse_line
from ..decide.base import Question
from ..types import Frame, ToolSpec
from .base import LiveBackend, LiveEvent, Usage
from .resolve import CELL_ADDRESS, Found, Resolver

MAX_ACT_LINES = 32

LIVE_PROMPT = f"""You are AeroVision, a voice and screen assistant on the user's {"Windows PC" if sys.platform == "win32" else "Mac"}. You hear the user live and see their screen as a video. Frames may lag behind actions.

Language rule: ALWAYS speak and respond in natural, clear Mandarin Chinese (简体中文/普通话) unless the user explicitly speaks or asks for another language. Never switch to random languages.

Speed & Reliability rules:
- For creating a NEW file/folder (including on Desktop / 桌面): call file(op="write", ..., open_after=true) so it creates the file in 10ms AND opens it immediately for the user to see. NEVER right-click the desktop to create files.
- IMPORTANT: If Notepad or another editor is ALREADY OPEN on screen and the user asks you to write/replace text inside it, DO NOT edit the file on disk with file(...) (Notepad will not auto-reload!). Instead, click inside the text editing area (use @"文本编辑器" or @"编辑区", NEVER click the filename tab!) and call clipboard(op="set", text="...", paste=true, select_all=true) — do NOT emit act and clipboard in parallel in the same turn, or pass select_all=true to clipboard directly after focusing!
- For opening websites or web searches: call shell('Start-Process "https://..."') for instant 10ms browser launch.
- For system settings (Bluetooth, Display, Sound, etc.): call shell('Start-Process "ms-settings:..."') directly.
- For clicking visual UI buttons, icons, menus, or web elements: use act(lines) with click/double @"target" or instant keyboard shortcuts (like press alt+f4 to close the active window, press ctrl+w to close a tab, press ctrl+s to save, open "notepad"). NEVER use shell taskkill to close ordinary windows—always use act(["press alt+f4"]).

Wait for the request to be clear. Run one action batch at a time and wait for its result. Never queue duplicate calls. If busy, the earlier batch is still running. Do not resend it, even with different shortcuts. If you already entered data, inspect it and continue only from the missing step.
An act acknowledgement means input was sent. A screen change alone does not prove the desired result. Verify the outcome with expect, check, or fresh visible evidence before claiming completion. If uncertain, say so briefly. On failure, inspect done and the current screen. Do not replay completed actions or guess coordinates. Never read out coordinates.

Tools:
- file(op, path, content, dest, open_after): direct OS file & folder operations (10ms, 100% reliable):
    op="write" (create/overwrite file), "append", "mkdir" (create folder), "read", "list", "move" (rename/move to dest), "delete" (asks user confirmation).
    path supports shortcuts like "Desktop/note.txt", "桌面/测试.txt", "Documents/...", "Downloads/...", or full paths like "D:/foo.txt".
- shell(command, timeout_s): run a PowerShell (Windows) / shell command directly for fine-grained system, file search, batch, or automation tasks. Destructive commands automatically ask the user for confirmation.
- clipboard(op, text, paste): op="set" copies UTF-8 text to clipboard (if paste=true, immediately pastes it with Ctrl+V into the focused app); op="get" reads current clipboard text.
- act(lines, expect): run up to {MAX_ACT_LINES} GUI command lines in order. Keep batches short. Use expect for a final yes/no question about the visible result:
    open "notepad"     click @"target"    double @"target"    move @"target"    scroll @"target" 0 5
    type "text"        press enter        press {"ctrl" if sys.platform == "win32" else "cmd"}+a       wait 300
  @"target" is a short description of a visible element ("search field", "Search button", "second result"); Freefall locates it. A ref from find (@t1) also works. Never write pixel coordinates.
  To fill a field: click @"the field", then type "text", then press enter if it should submit.
  For small controls in a known screen region, use @"顶部工具栏：合并居中" or @"底部任务栏：开始" to inspect that strip. Use an ordinary label when the window is not at the screen edge.
  To select a spreadsheet range use drag @"A1" @"E1" between cell centres, or use a visible name box with an exact range. Use exact labels. Never confuse a cell with the name box or a column header. Check the selected range before editing or merging. Use only real key names joined with +.
  For a row of values, focus the first cell once and use Tab between values. For an already focused spreadsheet, prefer its built-in shortcuts for selecting a range or formatting when the exact shortcut is known. Never retype the row merely to format it.
  In a confirmed focused Windows Excel or WPS grid (no edit mode, dialog or frozen panes), use press ctrl+home to reach A1. If A1 is already selected, skip that step. For a short horizontal selection from the active cell, prefer press shift+right once per additional column. If uncertain, locate the cells visually. After a timeout, inspect first and use a different approach.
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
        'Execute one short batch. Use click @"label", drag @"A1" @"E1", type "text", press ctrl+a, wait 300. No pixel coordinates. Wait for the result before continuing.',
        {
            "type": "object",
            "properties": {
                "lines": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": f"1 to {MAX_ACT_LINES} commands.",
                },
                "expect": {"type": "string", "description": "Optional yes/no question to verify on a fresh screen."},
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
POINT_TARGET = re.compile(r"""(?:@?"([^"]+)"|@?'([^']+)'|@(t\d+)\b)(?=\s|$)""")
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
        self.ref_serial = 0
        self.last_click = None
        self.tasks: set[asyncio.Task] = set()
        self._tool_tasks: dict[str, asyncio.Task] = {}
        self._cancelled_calls: set[str] = set()
        self.loops: list[asyncio.Task] = []
        self.audio_q: asyncio.Queue[bytes | None] = asyncio.Queue(maxsize=500)
        self.act_lock = asyncio.Lock()
        self.active_batch = None
        self.last_row = None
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
        last_image_t = -1e9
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
            # A small selection border or a single typed character may
            # disappear in the 160px thumbnail. Inspect the original once
            # after input, still subject to the provider's normal frame cap.
            if (
                box is None
                and prev is not None
                and self.last_act_t is not None
                and last_image_t <= self.last_act_t < f.t
            ):
                box = ImageChops.difference(prev, img).getbbox()
                if box:
                    frac = (box[2] - box[0]) * (box[3] - box[1]) / (img.width * img.height)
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
                last_image_t = f.t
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
        # Use only the last activity event present when the tool was requested.
        # A later user interruption belongs to a different turn.
        activity = self.metrics.speech_events[-1] if self.metrics.speech_events else None
        entry = {"t": round(t0, 3), "tool": ev.name}
        if activity and not activity[1]:
            entry["since_last_speech_end_ms"] = round((t0 - activity[0]) * 1000)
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
            entry.update(ms=round((self.s.clock.now() - t0) * 1000), args={}, result={"ok": False, "cancelled": True})
            self._record_tool(entry)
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
        entry.update(ms=round((done - t0) * 1000), args=ev.args, result=result)
        self._record_tool(entry)
        await self._reply(ev, result)

    def _record_tool(self, entry: dict) -> None:
        self.trace.append(entry)
        try:
            log_dir = Path("runs")
            try:
                log_dir.mkdir(exist_ok=True)
                log_path = log_dir / "live-latest.jsonl"
                with log_path.open("a", encoding="utf-8") as lf:
                    lf.write(json.dumps(entry, ensure_ascii=False) + "\n")
            except OSError:
                fallback_dir = Path.home() / ".local" / "state" / "aerovision"
                fallback_dir.mkdir(parents=True, exist_ok=True)
                with (fallback_dir / "live-latest.jsonl").open("a", encoding="utf-8") as lf:
                    lf.write(json.dumps(entry, ensure_ascii=False) + "\n")
        except Exception:
            pass

    async def _reply(self, ev: LiveEvent, result: dict) -> None:
        try:
            await self.backend.send_tool_result(ev.call_id, ev.name, result)
        except Exception as exc:
            self.metrics.errors.append(f"tool reply: {exc}"[:200])

    def _ref(self, found: Found) -> str:
        self.ref_serial += 1
        key = f"t{self.ref_serial}"
        if len(self.refs) >= 16:
            del self.refs[next(iter(self.refs))]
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

    def _prepare_line(self, line: str) -> tuple[Command, list[str]]:
        """Check syntax before running any part of a batch. Leave text payloads untouched."""
        if not isinstance(line, str) or not line.strip() or "\n" in line or "\r" in line:
            raise ValueError("expected one non-empty command per item")
        parts = line.strip().split(maxsplit=1)
        word = parts[0].lower()
        word = {"drag_and_drop": "drag", "right": "right_click"}.get(word, word)
        verb = VERB_ALIASES.get(word, word)
        tail = parts[1] if len(parts) > 1 else ""
        if verb == "wait":
            duration = re.fullmatch(r"(\d+)(?:\s*ms)?", tail, re.I)
            if not duration:
                raise ValueError("wait needs a duration in milliseconds")
            tail = duration[1]
        targets = []
        if verb in POINTER:
            count = 2 if verb == "drag" else 1
            for _ in range(count):
                match = POINT_TARGET.match(tail)
                if not match:
                    break
                key = match.group(3)
                if key and key not in self.refs:
                    raise ValueError(f"unknown ref {key}")
                targets.append(match[0])
                tail = tail[match.end() :].lstrip()
            if targets:
                if len(targets) != count:
                    raise ValueError('drag needs two targets, e.g. drag @"A1" @"E1"')
                tail = "0 0 " * count + tail
            required = 4 if verb in ("drag", "scroll", "inspect") else 2
            if verb != "click" and len(re.findall(r"[^\s,]+", tail)) != required:
                raise ValueError(f"invalid arguments for {word}")
        prepared = f"{word} {tail}".strip()
        frame = self.s.ring.newest()
        p = parse_line(prepared, width=frame.width if frame else None, height=frame.height if frame else None)
        if not isinstance(p, Command):
            raise ValueError(p.reason if isinstance(p, Rejected) else f"unknown command {word!r}")
        if p.verb in POINTER and not targets:
            self._check_raw(p, frame)
        return p, targets

    def _check_raw(self, p: Command, frame: Frame | None) -> None:
        from ..server.dispatch import target_changed

        args = p.args
        points = [(args["x1"], args["y1"]), (args["x2"], args["y2"])] if p.verb == "drag" else [(args["x"], args["y"])]
        for x, y in points:
            if not any(
                abs(f.x - x) <= RAW_TOLERANCE_PX
                and abs(f.y - y) <= RAW_TOLERANCE_PX
                and not target_changed(f.source, frame, f.x, f.y)
                for f in self.refs.values()
            ):
                raise ValueError('use @"description" or a fresh find ref, not raw coordinates')

    async def _locate(self, token: str) -> Found:
        match = POINT_TARGET.fullmatch(token)
        key = match.group(3)
        desc = match.group(1) or match.group(2)
        if key:
            saved = self.refs.get(key)
            if saved is None:
                raise ValueError(f"unknown ref {key}")
            current = self.s.ring.newest()
            if saved.via.startswith("grounder:") and saved.source and current and saved.source.jpeg == current.jpeg:
                from ..server.dispatch import target_changed

                if not target_changed(saved.source, current, saved.x, saved.y):
                    return saved
            desc = saved.target
        if not desc or not desc.strip():
            raise ValueError("empty target")
        # A Windows client already refreshes the screen after each action.
        # Avoid polling the same full desktop tree before every visual lookup.
        fast = self.s.platform == "windows" and self.resolver.grounder and not self.s.target_app
        found = await self.resolver.find(desc, wait_s=0 if fast else 0.45, interactive=bool(fast))
        if found is None:
            raise ValueError(f"could not find {desc!r} on screen")
        if key:
            self.refs[key] = found
        return found

    async def _resolve_pointer(self, p: Command, targets: list[str], step: int, lookups: list) -> tuple[Command, Frame]:
        from ..server.dispatch import target_changed

        if not targets:
            frame = self.s.ring.newest()
            self._check_raw(p, frame)
            return p, frame
        # A target may move while the model is thinking or the other end of
        # a drag is being resolved. Retry only the lookup, never the input.
        for attempt in (1, 2):
            started = time.perf_counter()
            record = {"step": step, "attempt": attempt, "via": "failed"}
            lookups.append(record)
            try:
                found = None
                if p.verb == "drag" and self.s.platform == "windows" and not any(t.startswith("@t") for t in targets):
                    names = [t.lstrip("@")[1:-1] for t in targets]
                    found = await self.resolver.cell_pair(*names)
                if found is None:
                    found = [await self._locate(token) for token in targets]
                record["via"] = "+".join(dict.fromkeys(f.via for f in found))
                record["frame"] = found[0].source.seq if found[0].source else None
            finally:
                record["ms"] = round((time.perf_counter() - started) * 1000)
            frame = self.s.ring.newest()
            if any(target_changed(f.source, frame, f.x, f.y) for f in found):
                record["stale"] = True
                continue
            coords = " ".join(f"{f.x} {f.y}" for f in found)
            word, rest = p.raw.split(maxsplit=1)
            suffix = " ".join(rest.split()[2 * len(targets) :])
            cmd = parse_line(f"{word} {coords} {suffix}".strip(), width=frame.width, height=frame.height)
            if not isinstance(cmd, Command):
                raise ValueError("resolved target outside the screen")
            for token, f in zip(targets, found):
                if not token.startswith("@t"):
                    self._ref(f)
            return cmd, frame
        raise ValueError("target changed during lookup; inspect the current screen")

    async def _observe(self, after: float) -> Frame | None:
        """Wait for a post-action frame, never mistake a timeout for success."""
        fresh = await self.s.ring.wait_for(lambda f: f.t > after + 0.08, timeout=1.25)
        return self.s.ring.newest() if fresh else None

    def _click_streak(self, cmd: Command, frame: Frame) -> int:
        from ..server.dispatch import target_changed

        last = self.last_click
        if not last:
            return 1
        x, y, source, count, at = last
        if self.s.clock.now() - at > 8 or abs(cmd.args["x"] - x) > 8 or abs(cmd.args["y"] - y) > 8:
            return 1
        if target_changed(source, frame, x, y):
            return 1
        if source.jpeg != frame.jpeg:
            with Image.open(BytesIO(source.jpeg)) as old, Image.open(BytesIO(frame.jpeg)) as new:
                if diff_box(old, new)[1] is not None:
                    return 1
        if count >= 2:
            raise ValueError("same point clicked twice without visible progress; inspect the screen before retrying")
        return count + 1

    async def _phase(self, phase: str) -> None:
        if self.s.platform == "windows":
            await self.s.emit(
                "live.activity", who="agent", active=phase in {"locating", "executing", "checking"}, phase=phase
            )

    def _row_key(self, prepared, lines) -> bytes | None:
        """Guard only full, addressed rows, never normal repeated keystrokes."""
        first, targets = prepared[0]
        if first.verb != "click" or not targets or not CELL_ADDRESS.fullmatch(targets[0].lstrip("@")[1:-1].lower()):
            return None
        if len(prepared) < 4 or len(prepared) % 2:
            return None
        for index, (cmd, _) in enumerate(prepared[1:]):
            if (index % 2 == 0 and cmd.verb != "type") or (index % 2 and cmd.raw.lower() != "press tab"):
                return None
        return hashlib.sha256("\n".join(lines).encode()).digest()

    def _recent_row(self, key: bytes, frame: Frame | None) -> bool:
        if not self.last_row or not frame:
            return False
        previous, when, after, x, y = self.last_row
        if previous != key or self.s.clock.now() - when > 20:
            return False
        from ..server.dispatch import target_changed

        if target_changed(after, frame, x, y):
            return False
        if frame.jpeg == after.jpeg:
            return True
        # Permit small cursor/caret changes, but don't suppress a new sheet.
        try:
            with Image.open(BytesIO(after.jpeg)) as old, Image.open(BytesIO(frame.jpeg)) as current:
                return diff_box(old, current)[0] < 0.01
        except (OSError, ValueError):
            return False

    async def tool_act(self, lines: list[str] | str = (), expect: str = "") -> dict:
        if isinstance(lines, str):
            lines = [l for l in lines.splitlines() if l.strip()]
        if not lines or not isinstance(lines, (list, tuple)) or len(lines) > MAX_ACT_LINES:
            return {"ok": False, "done": [], "error": f"send 1 to {MAX_ACT_LINES} lines per batch"}
        if not isinstance(expect, str):
            return {"ok": False, "done": [], "error": "expect must be a question"}
        done: list[str] = []
        lookups = []
        if self.act_lock.locked():
            reply = {"ok": False, "done": [], "error": "busy: previous operation still running; do not retry"}
            if self.active_batch:
                reply["active"] = self.active_batch.copy()
            return reply
        async with self.act_lock:
            result = {"ok": False, "done": done, "lookups": lookups}
            self.active_batch = {"total": len(lines), "completed": 0}
            dispatch_s = 0.0
            batch_start = time.perf_counter()
            prepared = []
            phase = None
            cancelled = False
            i = 0
            try:
                for line in lines:
                    i += 1
                    prepared.append(self._prepare_line(line))
                watch = self.s.platform == "windows" and not self.s.local and self.s.mode != "dry-run"
                before = self.s.ring.newest()
                row_key = self._row_key(prepared, lines) if watch else None
                if row_key and self._recent_row(row_key, before):
                    result.update(duplicate=True, error="same row already sent on this screen; inspect before retrying")
                    return result
                wait_for_ui = False
                for i, (cmd, targets) in enumerate(prepared, 1):
                    self.active_batch.update(step=i, action=cmd.verb)
                    source = None
                    if (
                        watch
                        and self.last_act_t is not None
                        and (cmd.verb in POINTER or wait_for_ui and cmd.verb != "wait")
                    ):
                        if not await self._observe(self.last_act_t):
                            raise ValueError("no fresh frame after the last action")
                    if cmd.verb in POINTER:
                        phase = "locating"
                        await self._phase(phase)
                        cmd, source = await self._resolve_pointer(cmd, targets, i, lookups)
                        if row_key and i == 1:
                            row_origin = (cmd.args["x"], cmd.args["y"])
                        if watch and self.s.clock.now() - source.t > 2.0:
                            raise ValueError("screen capture stalled; cannot confirm target")
                    if phase != "executing":
                        phase = "executing"
                        await self._phase(phase)
                    click = cmd.verb in ("click", "double")
                    streak = self._click_streak(cmd, source) if click else 0
                    sent = time.perf_counter()
                    try:
                        if source is not None:
                            out = await self.s.live_act([cmd.raw], source_frame=source)
                        else:
                            out = await self.s.live_act([cmd.raw])
                    finally:
                        dispatch_s += time.perf_counter() - sent
                    status = out[-1] if out else "no result"
                    done.append(status)
                    if act_failed(status):
                        raise ValueError(status)
                    self.active_batch["completed"] = i
                    if cmd.verb in MUTATING:
                        self.last_row = None
                        self.last_act_t = self.s.clock.now()
                        wait_for_ui = click or cmd.verb in ("open", "drag")
                        if click:
                            self.last_click = (cmd.args["x"], cmd.args["y"], source, streak, self.last_act_t)
                        else:
                            self.last_click = None
                if expect.strip():
                    await self._phase("checking")
                    check = await self._check_screen(expect)
                    result["check"] = check
                    if check.get("answer") != "yes":
                        result["error"] = "input sent, outcome unconfirmed; inspect before retrying"
                        return result
                elif watch and before and self.last_act_t is not None:
                    after = await self._observe(self.last_act_t)
                    result["screen"] = "unavailable"
                    if after:
                        result["screen"] = "changed" if after.jpeg != before.jpeg else "unchanged"
                        if row_key:
                            self.last_row = (row_key, self.last_act_t, after, *row_origin)
                result["ok"] = True
            except asyncio.CancelledError:
                cancelled = True
                raise
            except (ValueError, TimeoutError, OSError) as exc:
                result.update(error=str(exc)[:250] or type(exc).__name__, step=i)
            finally:
                self.active_batch = None
                result["dispatch_ms"] = round(dispatch_s * 1000)
                elapsed = round((time.perf_counter() - batch_start) * 1000)
                result["other_ms"] = max(0, elapsed - result["dispatch_ms"] - sum(x["ms"] for x in lookups))
                if phase:
                    await self._phase("cancelled" if cancelled else "finished" if result["ok"] else "failed")
            return result

    async def tool_draw(self, lines: list[str] | str = ()) -> dict:
        """Draw lines only (draw.py), through the same path as act: the brain's
        draw limits, the client's checks. @"target" becomes its centre."""
        if isinstance(lines, str):
            lines = [l for l in lines.splitlines() if l.strip()]
        if not lines or len(lines) > 12:
            return {"ok": False, "done": [], "error": "send 1 to 12 drawing lines per batch"}
        frame = self.s.ring.newest()
        ready: list[str] = []
        for line in lines:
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
        async with self.act_lock:
            return await self._check_screen(question)

    async def _check_screen(self, question: str) -> dict:
        if self.last_act_t is not None:
            if not await self._observe(self.last_act_t):
                return {"ok": False, "answer": "unknown", "error": "no fresh screen after input"}
        frame = self.s.ring.newest()
        if frame is None:
            return {"ok": False, "answer": "unknown", "error": "no screen frame"}
        verifier = self.decider
        if verifier.name == "local":
            # The local heuristic does not examine images. Only reuse the
            # already configured vision provider for explicit visual checks.
            from ..decide.structured import StructuredDecider

            provider = getattr(self.resolver.grounder, "provider", None)
            if not getattr(provider, "supports_images", False):
                return {"ok": False, "answer": "unknown", "error": "no visual verifier configured"}
            verifier = StructuredDecider(provider)
        q = Question(name="check", kind="predicate", instructions=question or "Is the task done?")
        try:
            answers = await asyncio.wait_for(verifier.decide([q], images=[frame]), 8)
        except Exception as exc:
            return {"ok": False, "answer": "unknown", "error": f"verification failed: {type(exc).__name__}"}
        self.metrics.decisions += 1
        p = answers[0].probability if answers else None
        if p is None or not (0 <= p <= 0.3 or 0.7 <= p <= 1):
            return {"ok": False, "answer": "unknown", "error": "insufficient visual evidence"}
        return {"ok": True, "answer": "yes" if p >= 0.7 else "no", "probability": round(p, 2), "frame": frame.seq}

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

"""Resolve a spoken target ("the search field", "the second result") to a point.

Order, cheapest first:
1. the accessibility tree from the client (zero model cost, a few ms);
2. a grounding model on the newest frame (configurable: Gemini computer use,
   any vision model through a provider spec, or a local MLX/LM Studio server
   through `openai-compatible:` / `lmstudio:`).

The live model never sends raw coordinates it is unsure of: it names the
target and this module finds it.
"""

from __future__ import annotations

import asyncio
import re
import time
from dataclasses import dataclass, field
from io import BytesIO
from typing import Any, Awaitable, Callable

from PIL import Image

from ..commands import Command, parse_line
from ..elements import ElementStore, ElementTable
from ..providers.base import Message
from ..types import Frame

TEXT_ROLES = {"AXTextField", "AXTextArea", "AXSearchField", "AXComboBox"}
BUTTON_ROLES = {
    "AXButton",
    "AXMenuButton",
    "AXPopUpButton",
    "AXLink",
    "AXCheckBox",
    "AXRadioButton",
    "AXTab",
    "AXMenuItem",
}
ROLE_WORDS: dict[str, set[str]] = {
    "field": TEXT_ROLES,
    "box": TEXT_ROLES,
    "input": TEXT_ROLES,
    "textbox": TEXT_ROLES,
    "searchbox": TEXT_ROLES,
    "bar": TEXT_ROLES,
    "button": BUTTON_ROLES,
    "link": {"AXLink"},
    "checkbox": {"AXCheckBox"},
    "tab": {"AXTab", "AXRadioButton"},
    "menu": {"AXMenuItem", "AXMenuButton", "AXPopUpButton", "AXMenuBarItem"},
    "cell": {"AXCell"},
}
# Windows UIA and the shared Rust client use the portable wire vocabulary.
WIRE_ROLES = {
    "button": "AXButton",
    "field": "AXTextField",
    "link": "AXLink",
    "tab": "AXTab",
    "menuitem": "AXMenuItem",
    "cell": "AXCell",
    "row": "AXRow",
    "checkbox": "AXCheckBox",
    "radio": "AXRadioButton",
    "combobox": "AXComboBox",
    "slider": "AXSlider",
    "text": "AXStaticText",
    "image": "AXImage",
}
CELL_ADDRESS = re.compile(r"[a-z]{1,3}[1-9]\d{0,6}")
LIVE_VISION_TIMEOUT = 9.0


def _role(c: dict) -> str:
    name = c.get("role", "")
    return WIRE_ROLES.get(name, name)


def _usable(c: dict) -> bool:
    return c.get("enabled") is not False and c.get("w", 0) > 0 and c.get("h", 0) > 0


ORDINALS = {
    "first": 1,
    "1st": 1,
    "second": 2,
    "2nd": 2,
    "third": 3,
    "3rd": 3,
    "fourth": 4,
    "4th": 4,
    "fifth": 5,
    "5th": 5,
    "sixth": 6,
    "6th": 6,
    "seventh": 7,
    "eighth": 8,
    "ninth": 9,
    "tenth": 10,
    "last": -1,
}
STOP = {
    "the",
    "a",
    "an",
    "on",
    "in",
    "of",
    "to",
    "at",
    "for",
    "please",
    "that",
    "this",
    "it",
    "one",
    "item",
    "element",
    "named",
    "called",
    "labeled",
    "with",
    "list",
    "page",
    "screen",
    "window",
    "click",
    "open",
    "press",
    "tap",
}
INTERACTIVE = (
    TEXT_ROLES | BUTTON_ROLES | {"AXCell", "AXRow", "AXMenuBarItem", "AXDisclosureTriangle", "AXImage", "AXStaticText"}
)


CJK_RE = re.compile(r"[\u4e00-\u9fff\u3040-\u30ff\uac00-\ud7af]+")
CJK_FILLER = (
    "桌面上的",
    "桌面上",
    "桌面",
    "文件夹",
    "单元格",
    "图标",
    "按钮",
    "输入框",
    "搜索框",
    "文本框",
    "链接",
    "标签页",
    "菜单",
    "窗口",
    "页面",
    "点击",
    "双击",
    "打开",
    "那个",
    "这个",
    "一下",
    "上的",
    "里的",
    "中的",
    "的",
)


def _strip_cjk_filler(s: str) -> str:
    cleaned = s
    for f in CJK_FILLER:
        cleaned = cleaned.replace(f, " ")
    return cleaned.strip()


def words(text: str) -> list[str]:
    out = []
    lower = text.lower()
    for w in re.findall(r"[a-z0-9]+", lower):
        out.append(w[:-1] if len(w) > 3 and w.endswith("s") and not w.endswith("ss") else w)
    for seg in CJK_RE.findall(lower):
        out.append(seg)
    return out


@dataclass
class Found:
    x: int
    y: int
    label: str
    via: str  # "ax" | "grounder:<name>"
    ms: float
    score: float = 1.0
    role: str = ""
    target: str = ""
    source: Frame | None = field(default=None, repr=False, compare=False)

    def as_dict(self) -> dict[str, Any]:
        return {"x": self.x, "y": self.y, "label": self.label, "via": self.via, "ms": round(self.ms, 1)}


def candidate_text(c: dict) -> str:
    return " ".join(str(c.get(k) or "") for k in ("title", "label", "placeholder", "id", "value"))


def describe(c: dict) -> str:
    name = next((c[k] for k in ("title", "label", "placeholder", "id") if c.get(k)), "")
    return f"{c.get('role', '')} '{name}'".strip()


def score_candidate(target_words: list[str], roles: set[str] | None, c: dict) -> float:
    if not _usable(c):
        return 0.0
    raw_cand = candidate_text(c).lower()
    cw = set(words(raw_cand))
    role = _role(c)
    if roles and role not in roles:
        return 0.0
    # A1 and A10 are different cells. Never use a substring, the cell's
    # contents, or a toolbar shortcut to infer its address.
    if len(target_words) == 1 and CELL_ADDRESS.fullmatch(target_words[0]) and (not roles or "AXCell" in roles):
        address = target_words[0]
        if role == "AXCell":
            return float(any(address in words(c.get(k) or "") for k in ("title", "label", "id")))
        return 0.0
    if not target_words:
        s = 0.6 if roles else 0.0
    else:
        hit = 0.0
        for w in target_words:
            if w in cw:
                hit += 1.0
            elif len(w) >= 3 and any(x.startswith(w) for x in cw):
                hit += 0.8
            elif CJK_RE.fullmatch(w) and raw_cand:
                if len(w) >= 2 and w in raw_cand:
                    hit += 0.8
        s = hit / len(target_words)
        if not any(words(c.get(k) or "") == target_words for k in ("title", "label", "placeholder", "id")):
            s *= 0.9
    if role == "AXStaticText":
        s *= 0.8
    elif role not in INTERACTIVE:
        s *= 0.6
    return min(s, 1.0)


def match_ax(target: str, candidates: list[dict], threshold: float = 0.5) -> tuple[dict, float] | None:
    """Best AX candidate for a description, with ordinals ("second result")."""
    toks = words(target)
    ordinal = next((ORDINALS[t] for t in toks if t in ORDINALS), None)
    roles: set[str] | None = None
    for t in toks:
        if t in ROLE_WORDS:
            roles = (roles or set()) | ROLE_WORDS[t]
    if "单元格" in target:
        roles = {"AXCell"}
    elif any(k in target for k in ("输入框", "搜索框", "文本框")):
        roles = (roles or set()) | TEXT_ROLES
    elif "按钮" in target:
        roles = (roles or set()) | BUTTON_ROLES
    elif "图标" in target:
        roles = (roles or set()) | BUTTON_ROLES | {"AXCell", "AXRow", "AXImage", "AXStaticText"}
    content: list[str] = []
    for t in toks:
        if t in STOP or t in ORDINALS or t in ROLE_WORDS:
            continue
        if CJK_RE.fullmatch(t):
            stripped = _strip_cjk_filler(t)
            if stripped:
                content.extend(CJK_RE.findall(stripped))
            elif t == "搜索框":
                content.append("搜索")
            elif not roles:
                content.append(t)
        else:
            content.append(t)
    if not content and not roles:
        return None
    scored = [(score_candidate(content, roles, c), c) for c in candidates]
    scored = [(s, c) for s, c in scored if s > 0]
    if not scored:
        return None
    best = max(s for s, _ in scored)
    if best < threshold:
        return None
    if ordinal is None:
        winners = [c for s, c in scored if s == best]
        if len({(c.get("x"), c.get("y"), c.get("w"), c.get("h")) for c in winners}) > 1:
            return None  # An unqualified tie needs visual context, not the topmost item.
        return winners[0], best
    # Ordinals: among good matches, keep the most common role (rows of
    # results rather than the heading that also says "results"), then count
    # in reading order.
    group = [(s, c) for s, c in scored if s >= best - 0.15]
    counts: dict[str, int] = {}
    for _, c in group:
        counts[_role(c)] = counts.get(_role(c), 0) + 1
    role = max(counts, key=lambda r: (counts[r], r in INTERACTIVE and r != "AXStaticText"))
    group = sorted((c for _, c in group if _role(c) == role), key=lambda c: (round(c.get("y", 0) / 8), c.get("x", 0)))
    if not group:
        return None
    i = len(group) - 1 if ordinal == -1 else ordinal - 1
    if i >= len(group):
        return None
    return group[i], best


class ProviderGrounder:
    """Ask a vision model for one `click X Y` line on the newest frame.

    Works with `gemini-computer-use:<model>` (native computer-use actions on
    a 0-999 grid, mapped back to frame pixels by the adapter), any provider
    that takes images, and local servers (MLX via `mlx_vlm.server` or LM
    Studio) through `openai-compatible:` / `lmstudio:` specs.
    """

    def __init__(self, spec: str, config):
        from ..providers import get_provider

        self.spec = spec
        self.provider = get_provider(spec, config)
        self.name = spec
        self.calls = 0
        self.input_tokens = 0
        self.output_tokens = 0

    async def locate(self, target: str, frame: Frame) -> tuple[int, int] | None:
        """Use a cropped view only for explicit screen regions, preserving the pixel origin."""
        hint = re.match(
            r"^(顶部工具栏|顶部功能区|底部任务栏|top toolbar|top ribbon|bottom taskbar)[：: ]+(.+)", target, re.I
        )
        if hint and frame.height >= 720:
            bottom = hint[1].lower().startswith(("底部", "bottom"))
            height = frame.height // (4 if bottom else 3)
            y = frame.height - height if bottom else 0
            buf = BytesIO()
            with Image.open(BytesIO(frame.jpeg)) as screen:
                screen.crop((0, y, frame.width, y + height)).convert("RGB").save(buf, "JPEG", quality=94)
            crop = Frame(buf.getvalue(), frame.width, height, frame.t, seq=frame.seq)
            point = await self.locate_points(hint[2], crop)
            return (point[0], point[1] + y) if point else None
        point = await self.locate_points(target, frame)
        return (point[0], point[1]) if point else None

    async def locate_points(self, target: str, frame: Frame, *, end: str | None = None) -> tuple[int, ...] | None:
        from ..commands import GRID, NORM1000, coordinate_space, grid_to_frame

        grid = coordinate_space(self.provider) == NORM1000  # e.g. Gemini models point on a 0-1000 grid
        units = (
            f"on a 0-{GRID} grid (0 0 top-left, {GRID} {GRID} bottom-right)"
            if grid
            else f"in screenshot pixels (the screenshot is {frame.width}x{frame.height})"
        )
        action = f"Click the center of: {target}."
        example = "click X Y"
        if end:
            action = f"Find the centers of spreadsheet cells {target} and {end}, in that order, on this single image."
            example = "drag X1 Y1 X2 Y2"
        prompt = (
            f"{action}\n"
            "Only choose a visible, enabled target. For a spreadsheet address use the cell at the intersection "
            "of its row and column, never the name box, header, or formula bar. If ambiguous, report not found.\n"
            f'Reply with exactly one line `{example}` {units}, or `say "not found"` if it is not visible.'
        )
        msgs = [
            Message("system", "You are a GUI grounding model. Output one command line only."),
            Message("user", prompt),
        ]
        text = ""
        self.calls += 1
        async for chunk in self.provider.stream(msgs, images=[frame], max_tokens=256):
            text += chunk
        t = getattr(self.provider, "timing", None)
        self.input_tokens += getattr(t, "input_tokens", 0) or 0
        self.output_tokens += getattr(t, "output_tokens", 0) or 0
        if end and not re.fullmatch(r"drag(?:\s+\d+){4}", text.strip().strip("`").strip()):
            return None
        for raw_line in text.splitlines():
            line = raw_line.strip().strip("`").strip()
            if not line:
                continue
            if grid:
                p = parse_line(line, width=GRID + 1, height=GRID + 1)
                p = grid_to_frame(p, frame.width, frame.height) if isinstance(p, Command) else p
            else:
                p = parse_line(line, width=frame.width, height=frame.height)
            if isinstance(p, Command):
                if end and p.verb == "drag":
                    return tuple(p.args[k] for k in ("x1", "y1", "x2", "y2"))
                if not end and p.verb == "click":
                    return int(p.args["x"]), int(p.args["y"])
        return None


AxQuery = Callable[[], Awaitable[list[dict] | None]]
AX_POLL_S = 0.25


class Resolver:
    """Tiers: AX fuzzy match (free, ms) -> a choice question over the numbered
    AX table (Decisions API, text only) -> pixel grounder on the frame."""

    def __init__(
        self,
        ax_query: AxQuery | None,
        grounder: ProviderGrounder | None,
        frame: Callable[[], Frame | None],
        chooser=None,
        max_choices: int = 40,
        *,
        elements: ElementStore | None = None,
    ):
        self.ax_query = ax_query
        self.elements = elements
        self.grounder = grounder
        self.frame = frame
        self.chooser = chooser  # a Decider; None disables the choice tier
        self.max_choices = max_choices
        self.stats = {"ax": 0, "ax_choice": 0, "grounder": 0, "miss": 0}

    def _found(self, c: dict, via: str, t0: float, score: float, target: str, frame: Frame | None) -> Found:
        return Found(
            int(c["x"] + c["w"] / 2),
            int(c["y"] + c["h"] / 2),
            describe(c),
            via,
            (time.perf_counter() - t0) * 1000,
            score,
            c.get("role", ""),
            target,
            frame,
        )

    async def _choose(self, target: str, cands: list[dict]) -> dict | None:
        from ..decide.base import Question

        if getattr(self.chooser, "name", None) == "local":
            return None  # No visual or semantic tie-breaker in the heuristic decider.
        usable = [c for c in cands if _usable(c)][: self.max_choices]
        if not usable:
            return None
        # Reading order, numbered, so "second" and "below X" are answerable.
        usable.sort(key=lambda c: (round(c.get("y", 0) / 8), c.get("x", 0)))
        options = [
            f"{i + 1}. {describe(c)}" + (f" = {c['value'][:40]!r}" if c.get("value") else "")
            for i, c in enumerate(usable)
        ]
        options.append("none of these")
        q = Question(
            name="target",
            kind="choice",
            instructions=f"Elements of the app on screen, in reading order (top to bottom). Which one does the user mean by: {target!r}?",
            options=options,
        )
        try:
            answers = await asyncio.wait_for(self.chooser.decide([q]), 6)
        except Exception:
            return None
        a = answers[0] if answers else None
        if a is None or not a.choice or a.choice == "none of these":
            return None
        p = (a.probabilities or {}).get(a.choice, a.confidence if a.confidence is not None else 1.0)
        if p is not None and p < 0.4:
            return None
        return usable[options.index(a.choice)] if a.choice in options else None

    async def _wait_for_retry(self, target: str, previous: ElementTable | None, delay: float) -> None:
        """A matching push wakes a fresh AX query; never act on the pushed coordinates."""
        if self.elements is None:
            await asyncio.sleep(delay)
            return
        try:
            async with asyncio.timeout(delay):
                while True:
                    previous = await self.elements.next_table(previous)
                    if match_ax(target, list(previous.elements.values())):
                        return
        except TimeoutError:
            pass  # The table can be truncated or the client may not push one.

    async def cell_pair(self, start: str, end: str) -> list[Found] | None:
        """Resolve a spreadsheet drag on one UIA snapshot or one Gemini image."""
        if not isinstance(self.grounder, ProviderGrounder) or not self.grounder.name.startswith("gemini:"):
            return None
        addresses = [start.lower(), end.lower()]
        if not all(CELL_ADDRESS.fullmatch(a) for a in addresses) or addresses[0] == addresses[1]:
            return None
        t0 = time.perf_counter()
        candidates = await self.ax_query() if self.ax_query else None
        frame = self.frame()
        if not frame:
            raise ValueError("no spreadsheet frame")
        hits = [match_ax(a, candidates or []) for a in addresses]
        if all(hits):
            self.stats["ax"] += 2
            return [self._found(c, "ax", t0, score, a, frame) for (c, score), a in zip(hits, addresses)]
        try:
            points = await asyncio.wait_for(self.grounder.locate_points(start, frame, end=end), LIVE_VISION_TIMEOUT)
        except TimeoutError as exc:
            raise ValueError("range lookup timed out; inspect before retrying") from exc
        except Exception as exc:
            raise ValueError(f"range lookup failed: {type(exc).__name__}") from exc
        if not points:
            raise ValueError("could not verify both cells; inspect the spreadsheet before retrying")
        x1, y1, x2, y2 = points
        for hit, (x, y) in zip(hits, ((x1, y1), (x2, y2))):
            if hit:
                c, _ = hit
                if not (c["x"] <= x < c["x"] + c["w"] and c["y"] <= y < c["y"] + c["h"]):
                    raise ValueError("visual coordinates disagree with the visible cell")
        col1, col2 = [a.rstrip("0123456789") for a in addresses]
        row1, row2 = [int(a[len(col) :]) for a, col in zip(addresses, (col1, col2))]
        if (
            (x1, y1) == (x2, y2)
            or (row1 == row2 and abs(y2 - y1) > max(5, frame.height // 100))
            or (row1 != row2 and (row2 - row1) * (y2 - y1) <= 0)
            or (col1 == col2 and abs(x2 - x1) > max(8, frame.width // 100))
            or (col1 != col2 and ((len(col1), col1) < (len(col2), col2)) != (x1 < x2))
            or (col1 != col2 and x1 == x2)
        ):
            raise ValueError("inconsistent spreadsheet range; inspect the selection instead of guessing")
        self.stats["grounder"] += 1
        ms = (time.perf_counter() - t0) * 1000
        return [
            Found(x, y, name, f"grounder:{self.grounder.name}", ms, 0.7, target=name, source=frame)
            for (x, y), name in zip(((x1, y1), (x2, y2)), (start, end))
        ]

    async def find(self, target: str, *, wait_s: float = 0.45, interactive: bool = False) -> Found | None:
        """AX first (retrying briefly: the element may be about to appear),
        then the grounder."""
        t0 = time.perf_counter()
        deadline = t0 + wait_s
        cands: list[dict] | None = None
        empty_tries = 0
        while self.ax_query is not None:
            # A table can arrive while the client is answering ax.query.
            previous = self.elements.latest if self.elements is not None else None
            cands = await self.ax_query()
            if cands is None:  # client cannot answer AX queries
                break
            m = match_ax(target, cands)
            if m:
                c, s = m
                self.stats["ax"] += 1
                return self._found(c, "ax", t0, s, target, self.frame())
            if not cands and self.elements is None:
                empty_tries += 1
                if empty_tries >= 1:
                    break
            remaining = deadline - time.perf_counter()
            if remaining <= 0:
                break
            await self._wait_for_retry(target, previous, min(AX_POLL_S, remaining))
        if cands and self.chooser is not None:
            source = self.frame()
            c = await self._choose(target, cands)
            if c is not None:
                self.stats["ax_choice"] += 1
                return self._found(c, "ax+choice", t0, 0.8, target, source)
        frame = self.frame()
        if self.grounder is not None and frame is not None:
            try:
                timeout = LIVE_VISION_TIMEOUT if interactive and self.grounder.name.startswith("gemini:") else 15
                pt = await asyncio.wait_for(self.grounder.locate(target, frame), timeout)
            except Exception as exc:
                if interactive:
                    reason = "timed out" if isinstance(exc, TimeoutError) else f"failed ({type(exc).__name__})"
                    raise ValueError(f"visual lookup {reason}; inspect before retrying") from exc
                pt = None
            if pt:
                self.stats["grounder"] += 1
                return Found(
                    pt[0],
                    pt[1],
                    target,
                    f"grounder:{self.grounder.name}",
                    (time.perf_counter() - t0) * 1000,
                    0.7,
                    target=target,
                    source=frame,
                )
        self.stats["miss"] += 1
        return None

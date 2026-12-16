"""Live mode: offline tests (fake backend, local session, no network)."""

import array
import asyncio
import json
import math
from io import BytesIO
from unittest.mock import AsyncMock, Mock

import pytest
from PIL import Image

from freefall.config import Config
from freefall.elements import ElementStore
from freefall.live import Resolver, make_backend, match_ax
from freefall.live.agent import LiveAgent, act_failed, voiced
from freefall.live.base import LiveEvent, Usage, resample_pcm16
from freefall.live.fake import FakeLiveBackend
from freefall.live.gemini import GeminiLiveBackend, usage_from
from freefall.live.openai import OpenAIRealtimeBackend
from freefall.live.openai import usage_from as oa_usage
from freefall.server.session import Session
from freefall.types import Frame

FIXTURE = [
    dict(role="AXStaticText", value="Fixture", x=907, y=526, w=54, h=20),
    dict(role="AXTextField", placeholder="Search", id="search-field", x=907, y=558, w=259, h=20),
    dict(role="AXButton", label="Search", id="search-button", x=1172, y=558, w=57, h=20),
    dict(role="AXStaticText", id="result-label", value="Results for Jev", x=907, y=590, w=120, h=15),
    dict(role="AXButton", title="Jev result 1", id="result-1", x=907, y=612, w=90, h=16),
    dict(role="AXButton", title="Jev result 2", id="result-2", x=907, y=632, w=90, h=16),
    dict(role="AXButton", title="Jev result 3", id="result-3", x=907, y=652, w=90, h=16),
]


def tone(seconds, amp=0.3, rate=24000):
    a = array.array(
        "h", (int(amp * 32767 * math.sin(2 * math.pi * 220 * i / rate)) for i in range(int(seconds * rate)))
    )
    return a.tobytes()


def silence(seconds, rate=24000):
    return b"\0" * (int(seconds * rate) * 2)


def jpeg(w=1280, h=831):
    b = BytesIO()
    Image.new("RGB", (w, h), "black").save(b, "JPEG")
    return b.getvalue()


def test_match_ax_targets_and_ordinals():
    get = lambda t: (match_ax(t, FIXTURE) or ({},))[0].get("id")  # noqa: E731
    assert get("search field") == "search-field"
    assert get("the Search button") == "search-button"
    assert get("second result") == "result-2"
    assert get("the second result in the list") == "result-2"
    assert get("last result") == "result-3"
    assert get("send button") is None


def win_control(role, title, x=40, y=20, **props):
    return dict(role=role, title=title, x=x, y=y, w=60, h=20, **props)


def test_windows_roles_exact_names_enabled_and_unambiguous_cells():
    button = win_control("button", "合并居中")
    assert match_ax("合并居中按钮", [button])[0] is button
    assert match_ax("合并居中", [win_control("button", "合并")]) is None
    assert match_ax("合并", [button, win_control("button", "合并", y=60)])[0]["title"] == "合并"
    assert match_ax("合并居中", [button, dict(button, x=300)]) is None
    assert match_ax("合并居中", [dict(button, enabled=False, y=0), button])[0] is button
    assert match_ax("合并居中", [dict(button, enabled=False)]) is None
    field = win_control("field", "搜索")
    assert match_ax("搜索框", [field])[0] is field
    assert match_ax("Search field", [win_control("field", "Search")])
    wrong = [win_control("cell", "A10"), win_control("field", "名称框", value="A1")]
    correct = win_control("cell", "A1", y=140)
    assert match_ax("A1", wrong) is None
    assert match_ax("A1", wrong + [correct])[0] is correct
    assert match_ax("A1单元格", wrong + [correct])[0] is correct


def test_live_local_choice_never_guesses_the_only_unrelated_item():
    from freefall.decide.local import LocalDecider

    query = AsyncMock(return_value=[win_control("button", "取消")])
    resolver = Resolver(query, None, lambda: None, chooser=LocalDecider())
    assert asyncio.run(resolver.find("合并居中", wait_s=0)) is None


def test_voiced_and_resample():
    assert voiced(tone(0.04)) and not voiced(silence(0.04))
    out = resample_pcm16(tone(0.1), 24000, 16000)
    assert abs(len(out) // 2 - 1600) <= 1


def test_usage_cost():
    u = usage_from(
        {
            "promptTokensDetails": [
                {"modality": "AUDIO", "tokenCount": 1000},
                {"modality": "IMAGE", "tokenCount": 2000},
                {"modality": "TEXT", "tokenCount": 500},
            ],
            "responseTokenCount": 30,
            "thoughtsTokenCount": 20,
        }
    )
    assert (u.in_audio, u.in_image, u.in_text, u.out_text) == (1000, 2000, 500, 50)
    assert abs(u.cost("gemini-4-live") - (1000 * 3 + 2000 * 1 + 500 * 0.75 + 50 * 4.5) / 1e6) < 1e-12
    o = oa_usage(
        {"input_token_details": {"audio_tokens": 10, "image_tokens": 5}, "output_token_details": {"text_tokens": 3}}
    )
    assert (o.in_audio, o.in_image, o.out_text) == (10, 5, 3)
    assert Usage().cost("unknown-model") == 0.0


class StubGeminiSession:
    def __init__(self, msgs):
        self.msgs = list(msgs)

    async def recv_message(self):
        if not self.msgs:
            from freefall.providers.base import ProviderError

            raise ProviderError("closed")
        return self.msgs.pop(0)


def test_gemini_events_parsing():
    b = GeminiLiveBackend(api_key="k")
    b.session = StubGeminiSession(
        [
            {"voiceActivity": {"type": "ACTIVITY_START"}},
            {"serverContent": {"inputTranscription": {"text": "search for Jev"}}},
            {"toolCall": {"functionCalls": [{"id": "c1", "name": "act", "args": {"lines": ["press enter"]}}]}},
            {"serverContent": {"interrupted": True}},
            {
                "serverContent": {"outputTranscription": {"text": "Done."}, "turnComplete": True},
                "usageMetadata": {"promptTokenCount": 10, "responseTokenCount": 2},
            },
        ]
    )

    async def run():
        return [e async for e in b.events()]

    kinds = [(e.kind, e.name or e.text) for e in asyncio.run(run())]
    assert ("activity", "") in kinds
    assert ("transcript_in", "search for Jev") in kinds
    assert ("tool_call", "act") in kinds
    assert ("interrupted", "") in kinds
    assert ("transcript_out", "Done.") in kinds and ("turn_complete", "") in kinds
    assert kinds[-1][0] == "closed"


def test_openai_session_update_has_tools_and_vad():
    b = OpenAIRealtimeBackend(api_key="k")
    from freefall.live import TOOLS

    s = b.session_update("sys", TOOLS)["session"]
    assert {t["name"] for t in s["tools"]} == {
        "act",
        "find",
        "check",
        "say",
        "task",
        "draw",
        "file",
        "shell",
        "clipboard",
    }
    assert s["audio"]["input"]["turn_detection"]["interrupt_response"] is True
    assert b.prefers_crops and b.max_fps <= 1


@pytest.mark.parametrize(("limit", "expected"), [(1, "FFFFF"), (2, "FCFFC"), (3, "FCCFC")])
def test_openai_crops_keep_a_full_screen_in_context(limit, expected):
    from freefall.live.agent import LiveAgent

    # F = full screen, C = crop. Two small changes, a new screen, then a small change.
    screen = Image.new("RGB", (320, 160))
    frames = []
    boxes = [None, (16, 16, 48, 48), (256, 96, 288, 128), (0, 0, 320, 160), (80, 64, 112, 96)]
    for seq, box in enumerate(boxes, 1):
        if box:
            screen.paste("black" if seq == 5 else "white", box)
        buf = BytesIO()
        screen.save(buf, "JPEG")
        frames.append(Frame(buf.getvalue(), *screen.size, t=float(seq), seq=seq))

    async def run():
        session = Mock()
        session.ring.wait_for = AsyncMock(side_effect=frames)
        session.ring.newest.side_effect = frames
        backend = OpenAIRealtimeBackend(api_key="k")
        backend.keep_images = limit
        backend._ws = AsyncMock()
        agent = LiveAgent(session, backend, None, None)
        agent.frame_gap = lambda: 0
        with pytest.raises(StopAsyncIteration):
            await agent._frames()
        return [json.loads(call.args[0]) for call in backend._ws.send.await_args_list]

    # Replay the wire messages. Even between deletes a crop needs its full screen.
    retained = {}
    sent = ""
    for message in asyncio.run(run()):
        if message["type"] == "conversation.item.delete":
            del retained[message["item_id"]]
        else:
            assert len(retained) <= limit
            item = message["item"]
            content = item["content"]
            kind = "C" if content[0]["type"] == "input_text" else "F"
            if kind == "F":
                assert content[-1]["image_url"] == frames[len(sent)].data_url()
            retained[item["id"]] = kind
            sent += kind
        assert next(iter(retained.values())) == "F"
    assert sent == expected
    assert len(retained) <= limit


def test_openai_crops_cannot_outlive_their_screen(monkeypatch):
    cm = AsyncMock()
    first, second = AsyncMock(), AsyncMock()
    cm.__aenter__.side_effect = [first, second]
    monkeypatch.setattr("freefall.live.openai.connect", Mock(return_value=cm))

    async def run():
        backend = OpenAIRealtimeBackend(api_key="k")
        full = Frame(jpeg(320, 160), 320, 160, 0)
        crop = Frame(jpeg(16, 16), 16, 16, 1, meta={"crop": [8, 8, 16, 16]})
        await backend.connect("sys", [])
        assert await backend.send_frame(full)
        assert await backend.send_frame(crop, "update")
        assert not await backend.send_frame(crop, "update")
        await backend.close()
        await backend.connect("sys", [])
        assert not await backend.send_frame(crop, "update")
        assert await backend.send_frame(full)
        await backend.close()

    asyncio.run(run())
    # No deletes referencing image IDs from the old connection.
    assert [json.loads(c.args[0])["type"] for c in second.send.await_args_list] == [
        "session.update",
        "conversation.item.create",
    ]


def local_session():
    cfg = Config(provider="fake:scripted", decider="local", grounder="", live_provider="fake:fixture")
    s = Session(cfg)
    s.capabilities = {"ax.query"}
    s.ring.push(Frame(jpeg(), 1280, 831, s.clock.now()))
    seen = []

    async def ax_query():
        seen.append(1)
        return FIXTURE

    s.ax_query = ax_query
    return s, seen


@pytest.mark.parametrize("in_flight", [False, True])
def test_live_wakes_on_a_matching_table_but_uses_fresh_coordinates(monkeypatch, in_flight):
    # Make polling too late to pass, without relying on sub-250 ms scheduling.
    monkeypatch.setattr("freefall.live.resolve.AX_POLL_S", 30)

    async def run():
        s, _ = local_session()
        s.local, s.target_app = False, "FixtureApp"
        asked, release = asyncio.Event(), asyncio.Event()
        results = [dict(e, n=i) for i, e in enumerate(FIXTURE[4:], 1)]

        async def query():
            if not asked.is_set():
                asked.set()
                await release.wait()
                return []
            # The button moved between the push and the next AX read.
            return [results[0], dict(results[1], x=400)]

        s.ax_query = AsyncMock(side_effect=query)
        await s.live_start()
        try:
            if not in_flight:
                release.set()
            lookup = asyncio.create_task(s.live.resolver.find("second result", wait_s=30))
            await asyncio.wait_for(asked.wait(), 2)
            data = dict(table="t1", frame_seq=1, frame=[1280, 831], elements=results)
            await s.receive(json.dumps(dict(type="ax.elements", data=data)))
            release.set()
            found = await asyncio.wait_for(lookup, 2)
            assert (found.x, found.y) == (445, 640)
            assert s.ax_query.await_count == 2
        finally:
            await s.close()

    asyncio.run(run())


def test_provider_disconnect_releases_live_session_for_restart():
    async def run():
        s, _ = local_session()
        s.emit = AsyncMock()
        await s.live_start()
        old = s.live
        old.backend.close = AsyncMock(wraps=old.backend.close)
        try:
            await old.backend.q.put(LiveEvent("closed"))
            await asyncio.wait_for(old.loops[0], 2)
            assert s.live is None
            assert all(task.done() for task in old.loops)
            old.backend.close.assert_awaited_once()
            await s.live_stop()  # A late client stop must not notify twice.
            await s.live_start()
            assert s.live is not None and s.live is not old
            states = [c.kwargs for c in s.emit.await_args_list if c.args[0] == "live.state"]
            assert [state["on"] for state in states] == [True, False, True]
            assert states[1]["error"] == "live session closed"
        finally:
            await s.live_stop()

    asyncio.run(run())


def test_live_ignores_unchanged_and_unrelated_tables(monkeypatch):
    monkeypatch.setattr("freefall.live.resolve.AX_POLL_S", 30)

    async def run():
        store = ElementStore()
        store.receive(dict(table="a", frame_seq=1, frame=[1280, 831], elements=[dict(FIXTURE[2], n=1)]))
        query = AsyncMock(return_value=[])
        resolver = Resolver(query, None, lambda: None, elements=store)
        lookup = asyncio.create_task(resolver.find("Search button", wait_s=30))
        await asyncio.sleep(0)
        store.receive(dict(table="a", frame_seq=2, frame=[1280, 831], unchanged=True))
        await asyncio.sleep(0)
        store.receive(dict(table="b", frame_seq=3, frame=[1280, 831], elements=[dict(FIXTURE[4], n=1)]))
        await asyncio.sleep(0)
        lookup.cancel()
        with pytest.raises(asyncio.CancelledError):
            await lookup
        assert query.await_count == 1

    asyncio.run(run())


def test_live_ax_poll_still_finds_a_target_missing_from_the_table():
    async def run():
        store = ElementStore()
        query = AsyncMock(side_effect=[[], FIXTURE])
        resolver = Resolver(query, None, lambda: None, elements=store)
        found = await resolver.find("second result", wait_s=0.05)
        assert found.via == "ax" and query.await_count == 2

    asyncio.run(run())


def test_late_disconnect_cleanup_does_not_turn_off_replacement():
    async def run():
        s, _ = local_session()
        s.emit = AsyncMock()
        await s.live_start()
        old = s.live
        closing, release = asyncio.Event(), asyncio.Event()

        async def slow_close():
            closing.set()
            await release.wait()

        old.backend.close = slow_close
        await old.backend.q.put(LiveEvent("closed"))
        try:
            await asyncio.wait_for(closing.wait(), 2)
            await s.live_stop()
            await s.live_start()
            replacement = s.live
            release.set()
            await asyncio.wait_for(old.loops[0], 2)
            assert replacement is not None and s.live is replacement and replacement is not old
            states = [c.kwargs["on"] for c in s.emit.await_args_list if c.args[0] == "live.state"]
            assert states[-1] is True and states.count(False) <= 1
        finally:
            release.set()
            await s.live_stop()

    asyncio.run(run())


def test_live_agent_end_to_end_with_fake_backend():
    async def run():
        s, seen = local_session()
        await s.live_start()
        assert isinstance(s.live.backend, FakeLiveBackend)
        # utterance 1, pause, utterance 2, pause: sent like a client mic
        for chunk in (tone(0.6), silence(0.5), tone(0.6), silence(0.5)):
            for i in range(0, len(chunk), 1920):
                s.media(bytes([2]) + b"\0" * 12 + chunk[i : i + 1920])
            await asyncio.sleep(0.05)
        for _ in range(100):
            if len(s.live.backend.results) >= 3:
                break
            await asyncio.sleep(0.05)
        results = s.live.backend.results
        trace = s.live.trace
        await s.live_stop()
        return results, trace, seen

    results, trace, seen = asyncio.run(run())
    acts = [r for n, r in results if n == "act"]
    assert len(acts) == 2 and all(a["ok"] for a in acts), results
    assert acts[0]["done"][0].startswith("click 1036 568")  # search field center
    assert acts[1]["done"][0].startswith("click 952 640")  # second result center
    assert seen and any(t.get("vad") == "end" for t in trace)


def test_act_rejects_raw_coordinates_and_unknown_refs():
    async def run():
        s, _ = local_session()
        await s.live_start()
        a = s.live
        raw = await a.tool_act(["click 100 100"])
        ref = await a.tool_act(["click @t9"])
        found = await a.tool_find("Search button")
        by_ref = await a.tool_act([f"click @{found['ref']}"])
        near = await a.tool_act(["click 1200 567"])  # within 16 px of a find result
        await s.live_stop()
        return raw, ref, found, by_ref, near

    raw, ref, found, by_ref, near = asyncio.run(run())
    assert not raw["ok"] and "raw coordinates" in raw["error"]
    assert not ref["ok"] and "unknown ref" in ref["error"]
    assert found["found"] and found["via"] == "ax"
    assert by_ref["ok"] and near["ok"]


def test_live_batch_preflight_no_truncation_or_partial_syntax_failures():
    async def run():
        s, _ = local_session()
        await s.live_start()
        try:
            agent = s.live
            s.live_act = AsyncMock(side_effect=lambda lines, **kw: [lines[0] + " (ok)"])
            for bad in ("press left windonw", "press menu merge items", "click 530 165", "click @t5", "drag @'A1' 1 2"):
                reply = await agent.tool_act(["press tab", bad])
                assert not reply["ok"] and not reply["done"] and reply["step"] == 2
            assert not (await agent.tool_act(["press tab"] * 33))["ok"]
            assert not (await agent.tool_draw(["clear"] * 13))["ok"]
            s.live_act.assert_not_awaited()
            reply = await agent.tool_act(["press tab"] * 16)
            assert reply["ok"] and len(reply["done"]) == s.live_act.await_count == 16
            literal = 'type "contact @t1"'
            assert (await agent.tool_act([literal]))["ok"]
            s.live_act.assert_awaited_with([literal])
            async with agent.act_lock:
                assert "busy" in (await agent.tool_act(["press tab"]))["error"]
        finally:
            await s.close()

    asyncio.run(run())


def test_live_spreadsheet_drag_and_ref_follow_moving_cells():
    async def run():
        s, _ = local_session()
        cells = [win_control("cell", "A1"), win_control("cell", "E1", x=440)]
        s.ax_query = AsyncMock(return_value=cells)
        await s.live_start()
        try:
            agent = s.live
            key = (await agent.tool_find("A1"))["ref"]
            cells[0]["x"] = 140
            r = await agent.tool_act([f'drag_and_drop @{key} @"E1"'])
            assert r["ok"] and r["done"][0].startswith("drag 170 30 470 30")
            assert not (await agent.tool_act(["drag 170 30 750 30"]))["ok"]
            r = await agent.tool_act(['scroll @"E1" 0 5'])
            assert r["done"][0].startswith("scroll 470 30 0 5")
            assert (await agent.tool_act(['click @"A1"']))["ok"]
            assert (await agent.tool_act(['click @"A1"']))["ok"]
            repeat = await agent.tool_act(['click @"A1"'])
            assert not repeat["ok"] and not repeat["done"] and "without visible progress" in repeat["error"]
        finally:
            await s.close()

    asyncio.run(run())


def test_live_windows_spreadsheet_drag_uses_one_snapshot_and_validates_both_cells():
    from freefall.live.resolve import ProviderGrounder

    class Stub:
        coordinate_space = "norm1000"
        reply = "drag 100 200 600 200"

        async def stream(self, msgs, images=None, max_tokens=0):
            self.prompt = msgs[-1].content
            yield self.reply

    async def run():
        s, _ = local_session()
        s.platform = "windows"
        s.ax_query = AsyncMock(return_value=[])
        await s.live_start()
        try:
            g = s.live.resolver.grounder = ProviderGrounder.__new__(ProviderGrounder)
            g.provider, g.name, g.calls, g.input_tokens, g.output_tokens = Stub(), "gemini:stub", 0, 0, 0
            s.live_act = AsyncMock(side_effect=lambda lines, **kw: [lines[0] + " (ok)"])
            lines = ['drag @"A1" @"H1"']
            r = await s.live.tool_act(lines)
            assert r["ok"] and g.calls == 1 and s.ax_query.await_count == 1
            assert "A1" in g.provider.prompt and "H1" in g.provider.prompt
            assert len(r["lookups"]) == 1 and r["done"] == ["drag 128 166 768 166 (ok)"]
            for bad in [
                "click 100 200",
                "drag 100 200 1001 200",
                "drag 100 200 600 400",
                "drag 100 200 100 200",
                "drag 600 200 100 200",
            ]:
                g.provider.reply = bad
                r = await s.live.tool_act(lines)
                assert not r["ok"] and not r["done"] and r["lookups"][0]["via"] == "failed"
            s.ax_query.return_value = [win_control("cell", "A1")]
            g.provider.reply = "drag 100 200 600 200"
            r = await s.live.tool_act(lines)
            assert not r["ok"] and "disagree" in r["error"]
            assert s.live_act.await_count == 1
            calls = g.calls
            s.ax_query.return_value = [win_control("cell", "A1"), win_control("cell", "H1", x=440)]
            s.ax_query.reset_mock()
            r = await s.live.tool_act(lines)
            assert r["ok"] and r["lookups"][0]["via"] == "ax"
            assert g.calls == calls and s.ax_query.await_count == 1
            s.ax_query.return_value = [win_control("button", "Other")]
            s.ax_query.reset_mock()
            g.provider.reply = "click 100 200"
            assert (await s.live.tool_act(['click @"A1"']))["ok"]
            assert s.ax_query.await_count == 1 and g.calls == calls + 1
        finally:
            await s.close()

    asyncio.run(run())


def test_live_block_identical_row_on_same_sheet_before_second_lookup():
    async def run():
        s, _ = local_session()
        s.platform = "windows"
        s.ax_query = AsyncMock(return_value=[win_control("cell", "A1")])
        await s.live_start()
        try:
            agent = s.live
            s.local, s.mode = False, "drive"
            s.emit = AsyncMock()
            s.live_act = AsyncMock(side_effect=lambda lines, **kw: [lines[0] + " (ok)"])
            agent._observe = AsyncMock(return_value=s.ring.newest())
            lines = ['click @"A1"', 'type "first"', "press tab", 'type "second"']
            assert (await agent.tool_act(lines))["ok"]
            phases = [c.kwargs["phase"] for c in s.emit.await_args_list if c.args[0] == "live.activity"]
            assert phases == ["locating", "executing", "finished"]
            duplicate = await agent.tool_act(lines)
            assert duplicate["duplicate"] and not duplicate["ok"] and not duplicate["done"]
            assert s.ax_query.await_count == 1 and s.live_act.await_count == 4
            previous = agent.last_row
            agent.last_row = (previous[0], previous[1] - 21, *previous[2:])
            assert not agent._recent_row(previous[0], s.ring.newest())
            agent.last_row = previous
            white = BytesIO()
            Image.new("RGB", (1280, 831), "white").save(white, "JPEG")
            s.ring.push(Frame(white.getvalue(), 1280, 831, s.clock.now()))
            assert (await agent.tool_act(lines))["ok"]
            assert s.ax_query.await_count == 2 and s.live_act.await_count == 8
        finally:
            await s.close()

    asyncio.run(run())


def test_live_timeout_and_cancellation_end_lookup_without_sending_input(monkeypatch):
    async def run():
        s, _ = local_session()
        s.platform = "windows"
        s.ax_query = AsyncMock(return_value=[])
        await s.live_start()
        try:
            s.emit, s.live_act = AsyncMock(), AsyncMock()
            entered = asyncio.Event()

            async def wait(target, frame):
                entered.set()
                await asyncio.Event().wait()

            grounder = s.live.resolver.grounder = Mock()
            grounder.name = "gemini:stub"
            grounder.locate = wait
            monkeypatch.setattr("freefall.live.resolve.LIVE_VISION_TIMEOUT", 0.02)
            lines = ['click @"A1"']
            result = await s.live.tool_act(lines)
            assert not result["ok"] and "timed out" in result["error"]
            monkeypatch.setattr("freefall.live.resolve.LIVE_VISION_TIMEOUT", 5.0)
            entered.clear()
            task = asyncio.create_task(s.live.tool_act(lines))
            await asyncio.wait_for(entered.wait(), 1)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
            assert not s.live.act_lock.locked() and s.live.active_batch is None
            phases = [c.kwargs["phase"] for c in s.emit.await_args_list if c.args[0] == "live.activity"]
            assert phases == ["locating", "failed", "locating", "cancelled"]
            s.live_act.assert_not_awaited()
        finally:
            await s.close()

    asyncio.run(run())


def test_live_busy_reports_progress_without_repeating_input():
    async def run():
        s, _ = local_session()
        await s.live_start()
        try:
            replies = []

            async def send(lines):
                replies.append(await s.live.tool_act(["press tab"]))
                return [lines[0] + " (ok)"]

            s.live_act = AsyncMock(side_effect=send)
            r = await s.live.tool_act(['type "private"', "press tab"])
            assert r["ok"] and s.live_act.await_count == 2
            assert all(not b["ok"] and not b["done"] for b in replies)
            assert replies[0]["active"] == {"action": "type", "step": 1, "completed": 0, "total": 2}
            assert replies[1]["active"] == {"action": "press", "step": 2, "completed": 1, "total": 2}
            assert s.live.active_batch is None
            assert r["dispatch_ms"] >= 0 and r["other_ms"] >= 0
        finally:
            await s.close()

    asyncio.run(run())


def test_live_visual_lookup_retries_changed_pixels_and_never_replays_an_old_point():
    async def run():
        s, _ = local_session()
        s.capabilities.clear()
        await s.live_start()
        try:
            a = s.live
            grounder = a.resolver.grounder = Mock()
            grounder.name = "stub"
            white = BytesIO()
            Image.new("RGB", (1280, 831), "white").save(white, "JPEG")
            frames = [white.getvalue(), jpeg()]

            async def locate(target, frame):
                if frame.seq == 1:
                    s.ring.push(Frame(frames[0], 1280, 831, s.clock.now()))
                    return (100, 100)
                return (500, 100)

            grounder.locate = AsyncMock(side_effect=locate)
            s.live_act = AsyncMock(side_effect=lambda lines, **kw: [lines[0] + " (ok)"])
            r = await a.tool_act(['click @"标记"'])
            assert r["ok"] and grounder.locate.await_count == 2
            assert [entry["attempt"] for entry in r["lookups"]] == [1, 2]
            assert r["lookups"][0]["stale"] and "stale" not in r["lookups"][1]
            s.live_act.assert_awaited_once_with(["click 500 100"], source_frame=s.ring.newest())

            async def changing(target, frame):
                s.ring.push(Frame(frames[(frame.seq + 1) % 2], 1280, 831, s.clock.now()))
                return (500, 100)

            grounder.locate = AsyncMock(side_effect=changing)
            r = await a.tool_act(['click @"标记"'])
            assert not r["ok"] and "target changed" in r["error"] and s.live_act.await_count == 1
        finally:
            await s.close()

    asyncio.run(run())


def test_live_stale_check_is_strict_after_confirmation():
    from freefall.commands import parse_line
    from freefall.server.dispatch import WireSink

    async def run():
        s, _ = local_session()
        s.local = False
        s.cmd_id = "c1"
        s.request = AsyncMock()
        sink = WireSink(s)
        sink.live_source = s.ring.newest()
        # The same pixels with a moved capture region are also stale.
        now = s.ring.push(Frame(jpeg(), 1280, 831, s.clock.now(), meta={"region": [5, 0, 1280, 831]}))
        reply = await sink.execute(parse_line("click 100 100"), now)
        assert reply.error == "stale_target"
        s.request.assert_not_awaited()
        await s.close()

    asyncio.run(run())


def test_live_check_reports_uncertainty_and_verifies_expect_on_new_frame():
    async def run():
        s, _ = local_session()
        await s.live_start()
        try:
            a = s.live
            assert (await a.tool_check("已合并吗？"))["answer"] == "unknown"
            a.decider = Mock()
            a.decider.decide = AsyncMock(return_value=[Mock(probability=0.5)])
            assert (await a.tool_check())["answer"] == "unknown"
            a._observe = AsyncMock(return_value=None)
            r = await a.tool_act(["press tab"], expect="已选中吗？")
            assert not r["ok"] and len(r["done"]) == 1 and r["check"]["answer"] == "unknown"
            assert a.decider.decide.await_count == 1
            a._observe = AsyncMock(return_value=s.ring.newest())
            a.decider.decide.return_value = [Mock(probability=0.9)]
            assert (await a.tool_act(["press tab"], expect="已选中吗？"))["ok"]
            a.decider.decide.return_value = [Mock(probability=0.1)]
            r = await a.tool_act(["press tab"], expect="已选中吗？")
            assert not r["ok"] and r["check"]["answer"] == "no"
        finally:
            await s.close()

    asyncio.run(run())


def test_live_visual_check_uses_configured_vision_only_with_a_fresh_frame():
    async def run():
        s, _ = local_session()
        await s.live_start()
        try:
            agent = s.live
            provider = Mock(supports_images=True)
            provider.name = "fixture"
            seen = []

            async def stream(messages, images, max_tokens):
                seen.append(images[0].seq)
                yield '{"answers":[{"name":"check","probability":0.98}]}'

            provider.stream = stream
            agent.resolver.grounder = Mock(provider=provider)
            s.platform, s.local, s.mode = "windows", False, "drive"
            s.live_act = AsyncMock(return_value=["press tab (ok)"])

            async def refresh():
                await asyncio.sleep(0.12)
                s.ring.push(Frame(jpeg(), 1280, 831, s.clock.now()))

            _, result = await asyncio.gather(refresh(), agent.tool_act(["press tab"], expect="已选中吗？"))
            assert result["ok"] and result["check"]["answer"] == "yes" and seen == [2]
        finally:
            await s.close()

    asyncio.run(run())


def test_live_sends_small_post_input_changes_even_when_thumbnail_is_unchanged():
    async def run():
        s, _ = local_session()
        await s.live_start()
        try:
            a = s.live
            a.frame_gap = lambda: 0
            sent = asyncio.Event()

            async def send(frame, note):
                sent.set()
                return True

            a.backend.send_frame = send
            await asyncio.wait_for(sent.wait(), 1)
            sent.clear()
            a.last_act_t = s.clock.now()
            image = Image.new("RGB", (1280, 831), "black")
            image.putpixel((50, 50), (255, 255, 255))
            buf = BytesIO()
            image.save(buf, "JPEG", quality=95)
            s.ring.push(Frame(buf.getvalue(), image.width, image.height, a.last_act_t + 0.2))
            await asyncio.wait_for(sent.wait(), 1)
            assert a.metrics.frames_sent == 2
        finally:
            await s.close()

    asyncio.run(run())


def test_draw_tool_draws_at_found_targets_and_never_acts():
    async def run():
        s, _ = local_session()
        await s.live_start()
        a = s.live
        circle = await a.tool_draw(['circle @"Search button" 30'])
        click = await a.tool_draw(["click 10 10"])
        boxed = await a.tool_draw(["box 1 1 5 5 @x"])  # this local session has no overlay to draw it
        await s.live_stop()
        return circle, click, boxed, s.acted

    circle, click, boxed, acted = asyncio.run(run())
    assert circle["ok"] and circle["done"][0].startswith("circle ") and circle["done"][0].split()[3] == "30"
    assert not click["ok"] and "not a draw line" in click["error"]
    assert not boxed["ok"] and "not drawn" in boxed["done"][0]
    assert acted == []


def test_frame_pacing_fast_when_speaking_slow_when_idle():
    async def run():
        s, _ = local_session()
        await s.live_start()
        a = s.live
        idle = a.frame_gap()
        a.last_voice_t = s.clock.now()
        talking = a.frame_gap()
        await s.live_stop()
        return idle, talking

    idle, talking = asyncio.run(run())
    assert idle == 3.0 and talking == 1.0


def test_live_protocol_events_route_audio_and_stop():
    class WS:
        def __init__(self):
            self.sent = []

        async def send(self, m):
            self.sent.append(m)

    async def run():
        s, _ = local_session()
        s.ws, s.local = WS(), False
        await s.receive(json.dumps({"type": "live.start", "data": {}}))
        s.media(bytes([2]) + b"\0" * 12 + tone(0.04))
        await asyncio.sleep(0.05)
        heard = s.live.metrics.audio_s
        await s.receive(
            json.dumps({"type": "computer.input.nack", "data": {"scope": "escape", "cmd_ids": [], "released": []}})
        )
        types = [json.loads(m)["type"] for m in s.ws.sent if isinstance(m, str)]
        return heard, s.live, types, len(s.audio)

    heard, live, types, buffered = asyncio.run(run())
    assert heard > 0 and buffered == 0  # live audio is not buffered for push-to-talk
    assert live is None  # Esc twice ends the live session
    assert types.count("live.state") == 2


def test_scripted_models_need_dry_run_or_a_declared_target_app():
    async def run():
        s, _ = local_session()
        s.local = False
        s.modes = {"dry-run", "background", "drive"}
        s.mode = "background"
        out = {"dry": s.scripted_ok("dry-run"), "bg_no_target": s.scripted_ok("background")}
        await s.live_start()
        out["live_act_no_target"] = await s.live_act(["press enter"])
        s.target_app = "FixtureApp"
        out["bg_target"] = s.scripted_ok("background")
        s.consent = True
        out["drive_target"] = s.scripted_ok("drive")
        await s.live_stop()
        return out

    out = asyncio.run(run())
    assert out["dry"] and not out["bg_no_target"] and out["bg_target"] and not out["drive_target"]
    assert out["live_act_no_target"][0].startswith("denied")


def test_grounder_follows_the_provider_coordinate_space():
    from freefall.live.resolve import ProviderGrounder

    class Stub:
        def __init__(self, space, reply):
            self.coordinate_space, self.reply, self.prompt = space, reply, ""

        async def stream(self, msgs, images=None, max_tokens=0):
            self.prompt = msgs[-1].content
            yield self.reply

    def grounder(provider):
        g = ProviderGrounder.__new__(ProviderGrounder)
        g.provider, g.calls, g.input_tokens, g.output_tokens = provider, 0, 0, 0
        return g

    frame = Frame(jpeg(1000, 800), 1000, 800, 0.0)
    grid = Stub("norm1000", "click 500 500")
    assert asyncio.run(grounder(grid).locate("Search", frame)) == (500, 400)
    assert "0-1000 grid" in grid.prompt
    px = Stub("pixels", "click 500 500")
    assert asyncio.run(grounder(px).locate("Search", frame)) == (500, 500)
    assert "1000x800" in px.prompt
    strip = Stub("pixels", "click 40 50")
    assert asyncio.run(grounder(strip).locate("底部任务栏：开始", frame)) == (40, 650)
    assert "1000x200" in strip.prompt
    assert asyncio.run(grounder(grid).locate("顶部工具栏：合并居中", frame)) == (500, 133)


def test_act_failed_ignores_words_inside_the_command():
    assert not act_failed('type "busy" (ok)')
    assert not act_failed('type "error log" (ok, simulated)')
    assert not act_failed('type "access denied" (ok)')
    assert not act_failed("click 1036 568 (ok)")
    assert act_failed("click 1 2 (denied: risk 1.00 (not confirmed))")
    assert act_failed("click 1 2 (error: stale_target)")
    assert act_failed("press escape (skipped: interrupted)")
    assert act_failed("press escape (refused: guide mode never acts)")
    assert act_failed("busy: a delegated task is running (task stop to cancel it)")
    assert act_failed("denied: scripted")
    assert act_failed("no result")
    assert act_failed('point "go" (pointer error (offline), setup 1 ms)')
    assert not act_failed('point "go" (pointer done, 1 steps, setup 1 ms)')


NAMES_THAT_LOOK_OK = ['button "Send (ok)"', 'button "Delete (ok, undo)"', 'link "Pay now (ok)"']


def test_act_failed_reads_only_the_trailing_outcome_not_a_quoted_name():
    # The gate's reason quotes the element name: "(ok" inside it is not the outcome.
    for name in NAMES_THAT_LOOK_OK:
        line = f"press #3 (denied: risky element {name} (not confirmed))"
        assert act_failed(line), line
    assert not act_failed("press #3 (ok)")
    assert act_failed('click 5 5 (denied: risk 1.00 for button "A (ok" (not confirmed))')  # unbalanced inside quotes


def test_act_failed_counts_backslashes_before_a_quote():
    # quote() writes a name ending in a backslash as two backslashes and the
    # closing quote: that quote is not escaped, so the name stays one string.
    from freefall.commands import quote

    for name in ["Send (ok) \\", "Send (ok)\\\\", "\\", '(ok) \\"']:
        line = f"press #3 (denied: risky element button {quote(name)} (not confirmed))"
        assert act_failed(line), line
        assert act_failed(f"press #3 (denied: button {quote(name)})"), line


def test_act_failed_fails_closed_when_no_outcome_group_reads():
    assert act_failed('press #3 (denied: button "Send (ok) \\" (not confirmed)')  # no closing group
    assert act_failed("something unexpected")
    assert not act_failed("press #3 (ok)")


def test_a_repeat_guard_skip_counts_as_not_run():
    assert act_failed("click 10 10 (skipped: the same action already ran in the last two turns)")


def test_tool_act_stops_after_a_refused_confirm_on_a_name_that_says_ok():
    async def run(name):
        s, _ = local_session()
        agent = LiveAgent.__new__(LiveAgent)
        agent.s = s
        agent.refs = {}
        agent.act_lock = asyncio.Lock()
        agent.last_act_t = None
        seen = []

        async def live_act(lines):
            seen.append(lines[0])
            if len(seen) == 1:
                return [f"{lines[0]} (denied: risky element {name} (not confirmed))"]
            return [f"{lines[0]} (ok)"]

        s.live_act = live_act
        out = await agent.tool_act(['type "pay"', 'type "after"'])
        return out, seen

    for name in NAMES_THAT_LOOK_OK:
        out, seen = asyncio.run(run(name))
        assert not out["ok"] and "not confirmed" in out["error"], name
        assert seen == ['type "pay"'], name  # the rest of the batch did not run


def test_tool_act_does_not_stop_after_typing_those_words():
    async def run():
        s, _ = local_session()
        agent = LiveAgent.__new__(LiveAgent)
        agent.s = s
        agent.refs = {}
        agent.act_lock = asyncio.Lock()
        agent.last_act_t = None
        seen = []

        async def live_act(lines):
            seen.append(lines[0])
            if lines[0].startswith("press"):
                return [f"{lines[0]} (denied: risk 1.00 (not confirmed))"]
            return [f"{lines[0]} (ok)"]

        s.live_act = live_act
        typed = await agent.tool_act(['type "busy"', 'type "error log"'])
        denied = await agent.tool_act(['type "hello"', "press return", 'type "after"'])
        return typed, denied, seen

    typed, denied, seen = asyncio.run(run())
    assert typed["ok"] and len(typed["done"]) == 2
    assert not denied["ok"] and "denied:" in denied["error"]
    assert seen == ['type "busy"', 'type "error log"', 'type "hello"', "press return"]


def test_live_act_blocks_another_turn_until_it_finishes():
    async def run():
        s, _ = local_session()
        entered = asyncio.Event()
        release = asyncio.Event()

        async def fresh():
            entered.set()
            await release.wait()

        s.fresh = fresh
        first = asyncio.create_task(s.live_act(["press escape"]))
        await entered.wait()
        assert s.acting
        second = await s.live_act(["press tab"])
        with pytest.raises(ValueError, match="busy"):
            await s.start("scroll down")
        release.set()
        done = await first
        assert not s.acting
        s.idle()
        s.job = asyncio.create_task(asyncio.Event().wait())
        try:
            busy = await s.live_act(["press escape"])
        finally:
            s.job.cancel()
        return second, done, busy

    second, done, busy = asyncio.run(run())
    assert second[0].startswith("busy")
    assert done[-1].startswith("press escape") and "(ok" in done[-1]
    assert busy[0].startswith("busy") and not busy[0].startswith("press")


def test_make_backend_specs():
    cfg = Config()
    assert make_backend("fake:fixture", cfg).name == "fake:fixture"
    try:
        make_backend("nope:x", cfg)
    except ValueError as exc:
        assert "unknown live provider" in str(exc)
    else:
        raise AssertionError


def test_gemini_events_respects_interaction_status_and_tool_cancel():
    b = GeminiLiveBackend(api_key="k")
    b.session = StubGeminiSession(
        [
            {
                "serverContent": {
                    "outputTranscription": {"text": "Thinking..."},
                    "turnComplete": True,
                    "interactionStatus": "IN_PROGRESS",
                }
            },
            {"toolCallCancellation": {"ids": ["c99"]}},
            {
                "serverContent": {
                    "outputTranscription": {"text": "Done."},
                    "turnComplete": True,
                    "interactionStatus": "IDLE",
                }
            },
        ]
    )

    async def run():
        return [e async for e in b.events()]

    events = asyncio.run(run())
    kinds = [(e.kind, e.text, e.args) for e in events]
    assert kinds == [
        ("transcript_out", "Thinking...", {}),
        ("tool_cancel", "", {"ids": ["c99"]}),
        ("transcript_out", "Done.", {}),
        ("turn_complete", "", {}),
        ("error", "closed", {}),
        ("closed", "", {}),
    ]


def test_gemini_backend_resamples_audio_to_16khz():
    b = GeminiLiveBackend(api_key="k")
    b.session = AsyncMock()
    pcm_24k = tone(0.1, rate=24000)
    asyncio.run(b.send_audio(pcm_24k, 24000))
    sent_pcm = b.session.send_audio.await_args.args[0]
    sent_rate = b.session.send_audio.await_args.kwargs["sample_rate"]
    assert sent_rate == 16000
    assert abs(len(sent_pcm) // 2 - 1600) <= 1


def test_live_agent_cancels_inflight_tool_on_tool_cancel():
    from freefall.live.agent import LiveAgent

    started = asyncio.Event()
    cancelled = asyncio.Event()

    async def slow_act(lines=()):
        started.set()
        try:
            await asyncio.sleep(10)
        except asyncio.CancelledError:
            cancelled.set()
            raise

    async def run():
        s, _ = local_session()
        await s.live_start()
        agent: LiveAgent = s.live
        agent.tool_act = slow_act  # type: ignore[method-assign]
        agent.backend.send_tool_result = AsyncMock()  # type: ignore[method-assign]
        await agent._on_event(LiveEvent("activity", active=False))
        await agent._on_event(LiveEvent("tool_call", call_id="c1", name="act", args={"lines": ["wait 100"]}))
        await asyncio.wait_for(started.wait(), 1)
        await agent._on_event(LiveEvent("tool_cancel", args={"ids": ["c1"]}))
        await asyncio.wait_for(cancelled.wait(), 1)
        await asyncio.sleep(0)
        assert agent.backend.send_tool_result.await_count == 0
        cancelled_entry = next(e for e in agent.trace if e.get("tool") == "act")
        assert cancelled_entry["args"] == {} and cancelled_entry["result"]["cancelled"]
        assert cancelled_entry["since_last_speech_end_ms"] >= 0
        await s.live_stop()

    asyncio.run(run())

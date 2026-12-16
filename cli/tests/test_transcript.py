from clanker.session import Session
from clanker.tui.transcript import TranscriptView


def test_transcript_view_reads_agent_loop_events(tmp_path):
    s = Session.create(tmp_path, tmp_path)
    s.append({"type": "session_start", "project": "p", "session_id": "x", "ts": "t0"})
    s.append({"type": "user", "content": "list files", "ts": "t1"})
    s.append({
        "type": "assistant", "content": None, "ts": "t2",
        "tool_calls": [{"id": "c1", "function": {"name": "list_files", "arguments": "{}"}}],
    })
    s.append({"type": "tool", "name": "list_files", "tool_call_id": "c1", "content": "a.py", "ts": "t3"})
    s.append({"type": "llm_call", "turn": 1, "usage": {"total_tokens": 3}, "ts": "t4"})
    s.append({"type": "assistant", "content": "There is a.py", "tool_calls": None, "ts": "t5"})

    view = TranscriptView(s)

    assert [m.role for m in view] == ["user", "assistant", "tool", "assistant"]
    assert [m.timestamp for m in view] == ["t1", "t2", "t3", "t5"]
    assert view[1].content == ""
    assert view[1].tool_names() == ["list_files"]
    # header() must not choke on the empty-content tool-call turn
    assert "[tools: list_files]" in view.header(1)


def test_plain_submit_path_appends_user_message(tmp_path, monkeypatch):
    # Regression: the submit path called transcript.Message(...), which
    # TranscriptView doesn't have, so submitting any prompt raised AttributeError.
    from clanker.tui.app import _run_plain
    from clanker.tui.buffer import TextBuffer
    from clanker.tui.history import PromptHistory

    s = Session.create(tmp_path, tmp_path)
    view = TranscriptView(s)
    inputs = iter(["hello"])

    def fake_input(prompt=""):
        try:
            return next(inputs)
        except StopIteration:
            raise EOFError

    monkeypatch.setattr("builtins.input", fake_input)
    _run_plain(TextBuffer(), PromptHistory(), view, s, run_agent=None)

    assert [(m.role, m.content) for m in view] == [("user", "hello")]

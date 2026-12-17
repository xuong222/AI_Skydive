"""Issue #86: Background mode never plans global shortcuts, and `done` after
`open "App"` is checked against the frontmost app."""
import asyncio
import sys

from freefall.act.events import HeldState
from freefall.act.executor import ExecResult
from freefall.brain import prompt
from freefall.brain.loop import background_command, global_shortcut, same_app, window_closed_without_a_later_frame
from freefall.commands import parse_line
from freefall.decide.fake import FakeDecider
from freefall.safety.gate import SafetyGate

from test_brain import make
from test_elements import table


def keys_down(backend):
    return [e.key for e in backend.posted if e.kind == "key_down"]


def test_prompt_launches_apps_with_open_not_spotlight():
    text = prompt._MAC_PROMPT
    assert 'open "App Name"' in text
    assert "cmd+space opens Spotlight" not in text and "cmd+tab switches apps" not in text


def test_background_context_names_the_mode():
    brain, provider, *_ = make(['done "ok"\n'], background=True)
    brain.cfg.dry_run = False
    asyncio.run(brain.run("open Google Chrome"))
    ctx = provider.calls[0]["messages"][1].content
    assert "Mode: background" in ctx and 'open "App Name"' in ctx
    assert 'type #N "text"' in ctx and "press #N" in ctx
    if sys.platform == "win32":
        assert "press alt+f4" in ctx


def test_global_shortcuts_are_recognised():
    assert global_shortcut(parse_line("press cmd+space", width=100, height=100))
    assert global_shortcut(parse_line("press cmd+tab", width=100, height=100))
    assert not global_shortcut(parse_line("press space", width=100, height=100))
    # On Windows `cmd` is the Windows key, so cmd+l is Win+L. On macOS it is the address bar.
    if sys.platform == "win32":
        assert global_shortcut(parse_line("press cmd+l", width=100, height=100))
        assert global_shortcut(parse_line("press win+r", width=100, height=100))
        assert global_shortcut(parse_line("press win+e", width=100, height=100))
    else:
        assert not global_shortcut(parse_line("press cmd+l", width=100, height=100))


def test_background_refuses_spotlight_and_skips_the_rest_of_the_turn():
    scripts = ['press cmd+space\ntype "Google Chrome"\npress return\ndone "Opened Google Chrome."\n',
               'open "Google Chrome"\ndone "Opened Google Chrome."\n']
    brain, provider, backend, _ = make(scripts, background=True, app_response_timeout_s=0.05, early_done_threshold=None)
    brain.cfg.dry_run = False
    brain.frontmost_app = lambda: "Google Chrome"
    result = asyncio.run(brain.run("Can you open up Google Chrome?"))
    # Nothing from the Spotlight turn reached the app, and its done was not taken.
    assert backend.posted == []
    assert result.status == "done" and result.turns == 2
    ctx2 = provider.calls[1]["messages"][1].content
    assert "refused: in Background mode" in ctx2 and 'open "App Name"' in ctx2
    assert "(skipped: an earlier line was refused)" in ctx2


def test_spotlight_still_runs_outside_background_mode():
    brain, provider, backend, _ = make(['press cmd+space\ndone "ok"\n'])
    asyncio.run(brain.run("t"))
    assert "space" in keys_down(backend)


def test_same_app_matching():
    assert same_app("Google Chrome", "Google Chrome")
    assert same_app("Chrome", "Google Chrome")
    assert same_app("Downloads", "Finder")  # a folder opens in Finder
    assert same_app("记事本", "Notepad")
    assert same_app("Notepad.exe", "记事本")
    assert not same_app("Google Chrome", "Safari")


def test_done_after_open_is_refused_while_another_app_is_in_front():
    scripts = ['open "Google Chrome"\ndone "Opened Google Chrome."\n',
               'open "Google Chrome"\ndone "Opened Google Chrome."\n']
    decider = FakeDecider({"risk": 0, "step_done": 0.95})  # the pixel judge alone would pass it
    brain, provider, backend, _ = make(scripts, decider=decider, max_turns=2, app_response_timeout_s=0.05,
                                       early_done_threshold=None)
    brain.cfg.dry_run = False
    brain.frontmost_app = lambda: "Safari"
    result = asyncio.run(brain.run("open Google Chrome"))
    assert result.status == "unverified" and result.verified_p == 0.0
    ctx2 = provider.calls[1]["messages"][1].content
    assert '"Google Chrome" is not in front (the frontmost app is "Safari")' in ctx2


def test_done_after_open_passes_when_the_app_is_in_front():
    brain, provider, backend, _ = make(['open "Chrome"\ndone "Opened Chrome."\n'], app_response_timeout_s=0.05)
    brain.cfg.dry_run = False
    brain.frontmost_app = lambda: "Google Chrome"
    result = asyncio.run(brain.run("open Chrome"))
    assert result.status == "done" and result.turns == 1


def test_done_check_is_skipped_when_the_front_app_is_unknown_or_dry_run():
    for dry, front in ((False, None), (True, "Safari")):
        brain, provider, backend, _ = make(['open "Google Chrome"\ndone "ok"\n'], app_response_timeout_s=0.05)
        brain.cfg.dry_run = dry
        brain.frontmost_app = lambda front=front: front
        result = asyncio.run(brain.run("open Google Chrome"))
        assert result.status == "done"


class _Seen:
    def __init__(self):
        self.held = HeldState()
        self.killswitch = None
        self.seen = []

    async def execute(self, cmd, frame):
        self.seen.append(cmd.raw)
        return ExecResult(cmd, posted_t=0.0)

    def release_all(self):
        return []


def _notepad_table():
    editor = dict(n=7, role="field", title="文本编辑器", x=2, y=80, w=1200, h=700)
    menu = dict(n=2, role="button", title="文件", x=8, y=8, w=60, h=28)
    return table(editor, menu, size=(1280, 831))


def test_background_pixel_type_becomes_the_notepad_field():
    """The failure was `click 400 300` then `press ctrl+end` then bare type.
    Background clients reject those. They become press #N, a caret wait, and type #N."""
    script = 'click 400 300\npress ctrl+end\ntype "freefall-bg"\ndone "typed"\n'
    brain, _, _, _ = make(script, background=True, max_turns=1, app_response_timeout_s=0.01, early_done_threshold=None)
    brain.cfg.dry_run = False
    elements = _notepad_table()

    class Elements:
        async def wait_for(self, seq, w, h):
            return elements

        def for_frame(self, w, h):
            return elements

    brain.elements = Elements()
    seen = _Seen()
    brain.executor = seen
    asyncio.run(brain.run("在记事本里输入 freefall-bg"))
    assert seen.seen == ['press #7', 'wait 1', 'type #7 "freefall-bg"', 'done "typed"']


def test_background_rewrite_leaves_a_miss_and_a_delete_alone():
    elements = _notepad_table()
    miss = parse_line("click 400 10", width=1280, height=831)
    assert background_command(miss, elements, None) is None
    delete = parse_line("press shift+delete", width=1280, height=831)
    assert background_command(delete, elements, None) is None
    caret = parse_line("press ctrl+end", width=1280, height=831)
    assert background_command(caret, elements, None) == "wait 1"
    bare = parse_line('type "freefall-bg"', width=1280, height=831)
    assert background_command(bare, elements, None) == 'type #7 "freefall-bg"'
    assert background_command(bare, elements, 2) == 'type #7 "freefall-bg"'  # #2 is a button, not a field


def test_a_close_button_on_a_window_sized_field_is_alt_f4():
    """One field covering the window has no close button. The top-right click
    closes the window. The middle of the field still focuses it. Alt+F4 is not
    a file delete, and Shift+Delete still asks."""
    window = dict(n=1, role="field", title="window", x=0, y=0, w=1280, h=778)
    elements = table(window, size=(1280, 778))
    close = parse_line("click 1240 12", width=1280, height=778)
    middle = parse_line("click 400 400", width=1280, height=778)
    if sys.platform == "win32":
        assert background_command(close, elements, None) == "press alt+f4"
        assert not global_shortcut(parse_line("press alt+f4", width=100, height=100))
        assert SafetyGate().needs_risk_check(parse_line("press alt+f4", width=100, height=100)) is False
        delete = SafetyGate().rule_check(parse_line("press shift+delete", width=100, height=100))
        assert delete is not None and delete.action == "confirm"
    else:
        assert background_command(close, elements, None) == "press #1"
    assert background_command(middle, elements, None) == "press #1"
    assert window_closed_without_a_later_frame(True, 1.0, 2.0)
    assert not window_closed_without_a_later_frame(True, 3.0, 2.0)
    assert not window_closed_without_a_later_frame(False, 1.0, 2.0)


def test_background_still_denies_dangerous_text_after_the_rewrite():
    script = 'type "sudo rm -rf /"\ndone "x"\n'
    brain, _, _, _ = make(script, background=True, max_turns=1, app_response_timeout_s=0.01, early_done_threshold=None)
    brain.cfg.dry_run = False

    class Elements:
        async def wait_for(self, seq, w, h):
            return _notepad_table()

        def for_frame(self, w, h):
            return _notepad_table()

    brain.elements = Elements()
    seen = _Seen()
    brain.executor = seen
    asyncio.run(brain.run("type a command"))
    assert seen.seen == ['done "x"']
    assert any("denied: dangerous shell text" in line for line in brain.confirmed)


def test_session_brain_knows_background_mode_and_the_reported_front_app():
    from freefall.config import Config
    from freefall.server.session import Session

    s = Session(Config(provider="fake:demo", decider="fake"))
    try:
        s.mode = "background"
        b = s.brain()
        assert b.cfg.background and b.frontmost_app() is None
        s.state["frontmost_app"] = "Google Chrome"
        assert b.frontmost_app() == "Google Chrome"
        s.mode = "drive"
        assert not s.brain().cfg.background
    finally:
        s.tasks.close()

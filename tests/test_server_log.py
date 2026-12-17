from freefall.server.session import server_log


def test_server_log_records_the_model_call_and_hides_chatter(capsys):
    server_log("turn 1: frame #4 age 12 ms, 640x360, 20 KB -> deepseek:deepseek-flash")
    server_log('cmd 1.1  open "notepad"')
    server_log("provider error: ProviderError: deepseek error: HTTP 401: invalid")
    server_log('  DENIED type "hi": background acts only through accessibility')
    out = capsys.readouterr().out
    assert "deepseek:deepseek-flash" in out
    assert "HTTP 401" in out
    assert "background acts only through accessibility" in out
    assert 'cmd 1.1  open "notepad"' in out
    server_log("gate: allow | 12 ms")
    assert "gate:" not in capsys.readouterr().out

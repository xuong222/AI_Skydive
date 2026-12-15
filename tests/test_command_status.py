"""CommandResult status rules on the frozen wire schema.

Loads ``D:\\xiangmu\\AI_Skydive.work\\protocol\\protocol\\freefall-protocol.v1.json``
by that absolute path (branch ``port/protocol``). Does not import the brain,
the server, or a Windows client.

The schema's ``status`` enum and ``description`` are the contract:

- ``accepted`` means the client has received the command; the action is not done.
- ``succeeded`` is the only status that means the step is done.
- ``unverified`` means the call returned but the app state was not seen; not done.
- ``ok: false`` with ``error`` and no ``status`` is a hard failure, and not done.
- A result that omits ``status`` stays valid for old clients.
- ``status`` together with ``ok: false``, ``status`` together with ``error``,
  and any unknown ``status`` are invalid. When ``status`` is present, ``ok``
  is true and ``error`` is absent.
"""

import json
from pathlib import Path

from jsonschema import Draft202012Validator

SCHEMA_PATH = Path(r"D:\xiangmu\AI_Skydive.work\protocol\protocol\freefall-protocol.v1.json")

STATUS_ENUM = ["accepted", "succeeded", "unverified"]

ACCEPTED = "accepted: the client has the command and the action is not finished."
SUCCEEDED = (
    "succeeded: the action finished and the runtime verified the resulting state; "
    "the brain treats the step as done only for this value."
)
UNVERIFIED = (
    "unverified: the call returned but the runtime cannot see that state, "
    "so the step is not done and its side effects are not assumed."
)
HARD_FAILURE = (
    "ok false with error is an explicit failure, including when a higher-privileged "
    "window refuses the action: that result is never status succeeded, and the step is not done."
)
STATUS_REQUIRES_OK = (
    "Optional status is the completion outcome when the client sends it, "
    "and then ok is true and error is absent."
)
OLD_CLIENTS = (
    "Clients that omit status keep the previous signal: ok true means the command finished."
)


def load_spec() -> dict:
    assert SCHEMA_PATH.is_absolute(), SCHEMA_PATH
    assert SCHEMA_PATH.is_file(), f"frozen schema missing: {SCHEMA_PATH}"
    return json.loads(SCHEMA_PATH.read_text(encoding="utf-8"))


def command_result(spec: dict) -> dict:
    return spec["$defs"]["CommandResult"]


def _validator(spec: dict, def_name: str) -> Draft202012Validator:
    return Draft202012Validator({"$defs": spec["$defs"], "$ref": f"#/$defs/{def_name}"})


def problems(spec: dict, instance: dict) -> list[str]:
    result = _validator(spec, "CommandResult")
    found = [f"{'/'.join(map(str, e.absolute_path))}: {e.message}" for e in result.iter_errors(instance)]
    envelope = {
        "type": "computer.command.results",
        "data": {"results": [instance]},
    }
    wire = Draft202012Validator(spec)
    found.extend(
        f"wire {'/'.join(map(str, e.absolute_path))}: {e.message}" for e in wire.iter_errors(envelope)
    )
    return found


def assert_valid(spec: dict, instance: dict) -> None:
    found = problems(spec, instance)
    assert not found, (instance, found)


def assert_invalid(spec: dict, instance: dict) -> None:
    found = problems(spec, instance)
    assert found, instance
    assert any(not item.startswith("wire ") for item in found), (instance, found)
    assert any(item.startswith("wire ") for item in found), (instance, found)


def base(**overrides) -> dict:
    result = {"cmd_id": "0001", "ok": True, "at": 1.0}
    result.update(overrides)
    return result


def test_status_enum_is_exactly_accepted_succeeded_unverified():
    spec = load_spec()
    defn = command_result(spec)
    assert defn["properties"]["status"]["enum"] == STATUS_ENUM
    assert spec["x-command-status"] == STATUS_ENUM
    assert "status" not in defn["required"]


def test_status_present_requires_ok_true_and_no_error():
    spec = load_spec()
    defn = command_result(spec)
    assert STATUS_REQUIRES_OK in defn["description"]

    matched = False
    for rule in defn["allOf"]:
        if_schema = rule.get("if", {})
        if "status" not in if_schema.get("required", []):
            continue
        then_props = rule["then"]["properties"]
        assert then_props["ok"] == {"const": True}
        assert then_props["error"] is False
        assert if_schema["properties"]["status"]["enum"] == STATUS_ENUM
        matched = True
    assert matched, "status does not force ok true and an absent error"

    for status in STATUS_ENUM:
        assert_valid(spec, base(status=status))
        assert_valid(spec, base(cmd_id="0004", at=1.6, status=status, observed={"via": "ax-press"}))


def test_accepted_means_received_not_done():
    spec = load_spec()
    description = command_result(spec)["description"]
    assert ACCEPTED in description
    # Received: the client has the command. Not done: the action is not finished.
    assert "the client has the command" in ACCEPTED
    assert "the action is not finished" in ACCEPTED
    assert "done only" not in ACCEPTED
    assert_valid(spec, {"cmd_id": "0003", "ok": True, "at": 1.5, "status": "accepted"})


def test_succeeded_is_the_only_value_that_means_the_step_is_done():
    spec = load_spec()
    description = command_result(spec)["description"]
    assert SUCCEEDED in description
    assert "the brain treats the step as done only for this value" in SUCCEEDED
    assert ACCEPTED in description and "done only" not in ACCEPTED
    assert UNVERIFIED in description and "done only" not in UNVERIFIED
    assert command_result(spec)["properties"]["status"]["enum"] == STATUS_ENUM
    assert_valid(spec, {"cmd_id": "0004", "ok": True, "at": 1.6, "status": "succeeded", "observed": {"via": "ax-press"}})


def test_unverified_means_call_returned_but_state_was_not_seen():
    spec = load_spec()
    description = command_result(spec)["description"]
    assert UNVERIFIED in description
    # The call returned, the runtime did not see the app state, and the step is not done.
    assert "the call returned" in UNVERIFIED
    assert "cannot see that state" in UNVERIFIED
    assert "the step is not done" in UNVERIFIED
    assert "done only" not in UNVERIFIED
    assert_valid(
        spec,
        {"cmd_id": "0005", "ok": True, "at": 1.7, "status": "unverified", "observed": {"via": "ax-value"}},
    )


def test_ok_false_with_error_and_without_status_is_a_hard_failure():
    spec = load_spec()
    description = command_result(spec)["description"]
    assert HARD_FAILURE in description
    assert "explicit failure" in HARD_FAILURE
    assert "never status succeeded" in HARD_FAILURE
    assert "the step is not done" in HARD_FAILURE

    failure = {"cmd_id": "0002", "ok": False, "at": 2.5, "error": "stale_target"}
    assert "status" not in failure
    assert failure["ok"] is False and failure["error"]
    assert_valid(spec, failure)
    assert failure in command_result(spec)["examples"]

    refused = {"cmd_id": "0006", "ok": False, "at": 3.0, "error": "higher_privilege"}
    assert_valid(spec, refused)
    stamped = dict(failure)
    stamped["status"] = "succeeded"
    assert_invalid(spec, stamped)


def test_result_without_status_remains_valid_for_old_clients():
    spec = load_spec()
    defn = command_result(spec)
    assert "status" not in defn["required"]
    assert OLD_CLIENTS in defn["description"]

    legacy_ok = {
        "cmd_id": "0001",
        "ok": True,
        "at": 1.25,
        "observed": {"via": "dry-run", "planned": ["mouse_move 640 360"]},
    }
    assert "status" not in legacy_ok
    assert_valid(spec, legacy_ok)
    assert legacy_ok == spec["$defs"]["CommandResults"]["examples"][0]["results"][0]

    legacy_error = {"cmd_id": "0002", "ok": False, "at": 2.5, "error": "stale_target"}
    assert "status" not in legacy_error
    assert_valid(spec, legacy_error)

    for example in defn["examples"]:
        assert_valid(spec, example)


def test_status_with_ok_false_or_error_or_unknown_status_is_invalid():
    spec = load_spec()
    for status in STATUS_ENUM:
        assert_invalid(spec, base(ok=False, status=status))
        assert_invalid(spec, base(status=status, error="stale_target"))
        assert_invalid(spec, base(ok=False, status=status, error="stale_target"))
        assert_invalid(spec, base(status=status, error=""))

    for status in ("done", "failed", "ok", "success", "verified", "pending", "error", "ACCEPTED", ""):
        assert_invalid(spec, base(status=status))
        assert_invalid(spec, base(ok=False, status=status, error="stale_target"))

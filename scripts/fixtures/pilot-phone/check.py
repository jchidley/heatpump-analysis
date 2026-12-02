"""Host-side assertions. Network requests execute *only* inside the app namespace."""
from datetime import datetime
import json
import subprocess
import sys
import time

mode, db, app = sys.argv[1:]


def execute(container, *args):
    p = subprocess.run(["podman", "--remote=false", "exec", container, *args],
                       capture_output=True, text=True, timeout=40)
    if p.returncode:
        raise RuntimeError(f"{args}: {p.stderr.strip()}")
    return p.stdout.strip()


def sql(query):
    return execute(db, "psql", "-XAtw", "-v", "ON_ERROR_STOP=1", "-U", "energy",
                   "-d", "energy", "-c", query)


def periods():
    return sql("SELECT row_to_json(p) FROM pilot_trial.period p ORDER BY started_at")


def open_mode():
    return sql("SELECT mode FROM pilot_trial.period WHERE ended_at IS NULL")


def events():
    return [json.loads(line) for line in execute(app, "cat", "/tmp/bus.jsonl").splitlines()]


def writes(rows):
    return [cmd for _, cmd, _ in rows if not cmd.startswith("read -f -c ")]


def ready(probe):
    for _ in range(40):
        try:
            probe()
            return
        except RuntimeError as e:
            last = e
            time.sleep(0.25)
    raise last


def curl(*args):
    return execute(app, "curl", "--noproxy", "*", "-fsS", "--max-time", "30", *args)


def action(name, success=True):
    response = json.loads(curl("-X", "POST", "http://127.0.0.1:3030/api/heating/action/" + name))
    assert response.get("ok") is success, (name, response)
    return response


def verified_before_open(rows, mode):
    assert open_mode() == mode
    opened_us = int(sql("SELECT (extract(epoch FROM started_at)*1000000)::bigint "
                        "FROM pilot_trial.period WHERE ended_at IS NULL"))
    fixed = [("HwcOpMode", "auto"), ("HwcSFMode", "auto"), ("HwcTempDesired", "45"),
             ("Z1DayTemp", "21"), ("Z1NightTemp", "19")]
    fixed.extend((f"HwcTimer_{day}", "04:00;07:00;13:00;16:00;22:00;-:-")
                 for day in "Monday Tuesday Wednesday Thursday Friday Saturday Sunday".split())
    for reg, value in fixed + [("Hc1HeatCurve", "0.55"),
                       ("Hc1MinFlowTempDesired", "19" if mode == "adaptive" else "20"),
                       ("Z1OpMode", "night" if mode == "adaptive" else "auto")]:
        # Must read the correct reply after any write to that register and before
        # the attributed interval begins, not just before the HTTP reply.
        last_write = max((t for t, cmd, _ in rows if t // 1000 <= opened_us and cmd.startswith(f"write -c 700 {reg} ")),
                         default=0)
        assert any(last_write < t and t // 1000 <= opened_us and
                   cmd == f"read -f -c 700 {reg}" and reply == value
                   for t, cmd, reply in rows), (mode, reg, rows)


ready(lambda: execute(app, "bash", "-ec",
                      "exec 3<>/dev/tcp/127.0.0.1/8888; echo 'read -f -c 700 Z1OpMode' >&3; "
                      "read -r v <&3; test \"$v\" = auto"))
assert open_mode() == "vaillant"
assert sql("SELECT count(*) FROM timescaledb_information.hypertables "
           "WHERE hypertable_name='emonth'") == "1"
if mode == "smoke":
    print("Smoke passed: isolated loopback eBUS and disposable Timescale ledger (no Rust binaries).")
    sys.exit()

ready(lambda: curl("http://127.0.0.1:3031/status"))
ready(lambda: curl("http://127.0.0.1:3030/"))
before, start = periods(), len(events())
preview = action("preview")
assert preview.get("summary") and any(cmd == "read -f -c 700 Hc1HeatCurve"
                                      for _, cmd, _ in events()[start:]), preview
assert not writes(events()) and periods() == before, "preview wrote a register or changed attribution"

# The phone supplies an explicit device timestamp; a retry sends the same
# observation ID and instant. Test all three sensations through the real hub proxy.
def feedback(body, via_hub=True):
    path = ("3030/api/heating/feedback" if via_hub else "3031/trial/feedback")
    raw = execute(app, "curl", "--noproxy", "*", "-sS", "--max-time", "30",
                  "-w", "\n%{http_code}", "-H", "Content-Type: application/json",
                  "--data-binary", json.dumps(body), "http://127.0.0.1:" + path)
    payload, status = raw.rsplit("\n", 1)
    return int(status), json.loads(payload)


def runtime_status():
    runtime = json.loads(curl("http://127.0.0.1:3031/status"))
    return {key: runtime[key] for key in ("mode", "handback_pending", "ledger_close_pending", "target_flow_c")}


runtime = runtime_status()
# Obsolete clients must not be able to switch *either* way. Test the actual
# controller routes, not the phone's allowlist or just the handler in isolation.
for path in ("kill", "mode/disabled", "mode/occupied", "mode/away",
             "mode/short-absence", "mode/monitor-only"):
    raw = execute(app, "curl", "--noproxy", "*", "-sS", "--max-time", "30",
                  "-w", "\n%{http_code}", "-X", "POST", "http://127.0.0.1:3031/" + path)
    body, code = raw.rsplit("\n", 1)
    assert code == "410" and json.loads(body)["ok"] is False, (path, raw)
assert not writes(events()) and periods() == before and runtime_status() == runtime, "legacy POST altered control"

at = sql("SELECT to_char(now() AT TIME ZONE 'UTC' - interval '20s', "
         "'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')")
hot = dict(observation_id="phone-hot", observed_at=at, person="Carol",
           room="  Guest bedroom  ", sensation="too_hot")
cold = dict(hot, observation_id="phone-cold", person="Sterling",
            room="Dining room", sensation="too_cold")
ok = dict(hot, observation_id="phone-ok", person="Jack",
          room="  Study  ", sensation="ok")
for observation in (hot, cold, ok):
    status, saved = feedback(observation)
    assert status == 200 and saved["ok"], (status, saved)
    assert {k: saved[k] for k in ("observation_id", "person", "room", "sensation")} == {
        **{k: observation[k] for k in ("observation_id", "person", "sensation")},
        "room": observation["room"].strip(),
    }, saved
    observed = datetime.fromisoformat(saved["observed_at"])
    assert observed == datetime.fromisoformat(at)
    assert datetime.fromisoformat(saved["recorded_at"]) > observed
    assert feedback(dict(observation, room=observation["room"].strip())) == (200, saved)

for changes in (dict(person="Jack"), dict(room="Study"), dict(sensation="too_cold"),
                dict(observed_at="2024-10-27T00:00:00Z")):
    status, conflict = feedback(dict(hot, **changes), via_hub=False)
    assert status == 409 and conflict["ok"] is False, (status, conflict)
    assert feedback(dict(hot, **changes))[1]["ok"] is False

for changes in (dict(person="carol"), dict(room="\u00a0 "), dict(room="é" * 81),
                dict(room=None), dict(sensation="warm"), dict(sensation="OK"), dict(observed_at=""),
                dict(observed_at="2024-10-27T00:00:00"), dict(observed_at="2999-01-01T00:00:00Z")):
    status, rejected = feedback(dict(hot, **changes), via_hub=False)
    assert status == 400 and rejected["ok"] is False, (status, rejected)
for required in ("room", "sensation"):
    partial = {key: value for key, value in ok.items() if key != required}
    assert feedback(partial, via_hub=False)[0] == 400
assert feedback(dict(ok, sensation="too_hot"), via_hub=False)[0] == 409

# Exact old clients still write an Aldora cold observation with no known room.
legacy = dict(observation_id="legacy-phone", observed_at=at)
status, saved = feedback(legacy, via_hub=False)
assert status == 200 and set(saved) == {"ok", "observation_id", "observed_at", "recorded_at"}
assert feedback(legacy, via_hub=False) == (200, saved)
assert sql("SELECT observation_id, person, coalesce(room, '<unknown>'), sensation "
           "FROM pilot_trial.feedback_attribution ORDER BY observation_id") == (
               "legacy-phone|Aldora|<unknown>|too_cold\n"
               "phone-cold|Sterling|Dining room|too_cold\n"
               "phone-hot|Carol|Guest bedroom|too_hot\n"
               "phone-ok|Jack|Study|ok"
           )
assert not writes(events()) and periods() == before and runtime_status() == runtime, "feedback altered control"

start = len(events())
action("start-trial")
verified_before_open(events()[start:], "adaptive")

# The real loop must see the synthetic plant and log a usable model decision;
# activation readbacks alone do not exercise actual adaptive flow control.
for _ in range(20):
    if sql("SELECT count(*) FROM adaptive_heating_mvp WHERE mode='heating_trial' "
           "AND model_required_flow IS NOT NULL AND leather_temp_c IS NOT NULL") != "0":
        break
    time.sleep(1)
else:
    raise AssertionError("no observed adaptive model decision before hand-back")

start = len(events())
action("handback")
verified_before_open(events()[start:], "vaillant")
before, start = periods(), len(events())
action("handback")
assert periods() == before and not writes(events()[start:]), "repeat handback changed ledger/plant"

# Refuse a wrong physical setpoint. Then fail late, *after* the flow floor has
# changed. An HTTP error alone does not establish that the interval was unscored.
adaptive_count = sql("SELECT count(*) FROM pilot_trial.period WHERE mode='adaptive'")
start = len(events())
execute(app, "touch", "/tmp/invalid")
action("start-trial", False)
invalid = events()[start:]
assert any(cmd.endswith(" Z1NightTemp") and reply == "30" for _, cmd, reply in invalid), invalid
assert not writes(invalid), invalid
execute(app, "rm", "/tmp/invalid")
assert sql("SELECT count(*) FROM pilot_trial.period WHERE mode='adaptive'") == adaptive_count
action("handback")
execute(app, "touch", "/tmp/partial")
start = len(events())
action("start-trial", False)
partial = events()[start:]
assert not open_mode(), "failed transition must leave an unverified ledger gap"
mutations = [(t, cmd) for t, cmd, _ in partial if cmd.startswith("write ")]
assert any(cmd == "write -c 700 Hc1MinFlowTempDesired 19" for _, cmd in mutations), partial
assert any(cmd == "write -c 700 Z1OpMode night" for _, cmd in mutations), partial
for t, _ in mutations:
    assert sql("SELECT count(*) FROM pilot_trial.comparison_windows "
               f"WHERE tstzrange(from_at,until_at,'[)') @> to_timestamp({t}/1e9)") == "0", partial
assert sql("SELECT count(*) FROM pilot_trial.period WHERE mode='adaptive'") == adaptive_count
allowed = {"Hc1HeatCurve", "Hc1MinFlowTempDesired", "Z1OpMode"}
for cmd in writes(events()):
    parts = cmd.split()
    assert len(parts) == 5 and parts[:3] == ["write", "-c", "700"] and parts[3] in allowed, cmd
execute(app, "rm", "/tmp/partial")
action("handback")
sql("SELECT pilot_trial.finish(now(),'fixture: operator finished')")
start, before = len(events()), periods()
action("start-trial", False)
action("handback")
assert not writes(events()[start:]) and periods() == before, "finished study mutated"

print("PASS: phone preview, comfort feedback/retries without control effects, verified start, idempotent handback, invalid/partial starts, heating-only writes")

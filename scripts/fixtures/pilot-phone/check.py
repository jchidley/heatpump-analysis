"""Host-side assertions. Network requests execute *only* inside the app namespace."""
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

# The same observation submitted twice is one cold report, not a mode action.
cold = json.dumps({"observation_id": "phone-e2e", "observed_at": sql("SELECT (now() - interval '20s')::text").replace(" ", "T") + ":00"})
for _ in range(2):
    reply = json.loads(curl("-X", "POST", "-H", "Content-Type: application/json",
                            "--data-binary", cold, "http://127.0.0.1:3030/api/heating/feedback"))
    assert reply.get("ok") and reply["observation_id"] == "phone-e2e", reply
assert sql("SELECT count(*) FROM pilot_trial.aldora_cold_feedback") == "1"
assert not writes(events()) and periods() == before, "feedback altered control"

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

print("PASS: phone preview, verified start, idempotent handback, invalid/partial starts, heating-only writes")

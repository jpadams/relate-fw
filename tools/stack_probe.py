#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.10"
# dependencies = ["pyserial>=3.5"]
# ///
"""Measure, on the device, the deepest level each recursion-inventory
construct survives (ADR-0982's constructs).

Run it against firmware built with the engine's ESP-IDF budget disabled to
re-measure `relate-parser/tests/espidf-stack-measurements.tsv` (needed when
the query worker stack, the weights or the budget change), or with the budget
on to check that every construct is refused before it can overflow:

    tools/stack_probe.py PORT ../relate-esp32/relate/relate-parser/tests/recursion-inventory.tsv out.tsv [names]

Crashes reboot the board; the probe waits for @@READY and continues.

Statement = PRE + OPEN*N + CORE + CLOSE*N + POST, as in
relate-parser/tests/recursion-inventory.tsv. Search: double N until a crash
or refusal (max 500, the ADR-0257 cap), then binary-search the boundary.
Output: one TSV line per construct: name, wasm cap, outcome, deepest ok N.
"""
import json, sys, time, serial

PORT, INVENTORY, OUT = sys.argv[1], sys.argv[2], sys.argv[3]
ONLY = set(sys.argv[4].split(",")) if len(sys.argv) > 4 else None

rows = []
for line in open(INVENTORY):
    f = line.rstrip("\n").split("\t")
    if f[0] == "construct":
        rows.append((f[1], f[2], f[3], f[4], f[5], f[6], int(f[7])))
# Flat chains (not nested in the text): no wasm cap, measured for the record.
rows += [("and_chain", "RETURN", " true AND", " true", "", "", 0),
         ("plus_chain", "RETURN", " 1 +", " 1", "", "", 0)]
if ONLY:
    rows = [r for r in rows if r[0] in ONLY]

if "://" in PORT:  # socket://localhost:5555: the firmware in QEMU
    port = serial.serial_for_url(PORT, timeout=0.2)
else:
    port = serial.Serial()
    port.port, port.baudrate, port.timeout = PORT, 115200, 0.2
    port.dtr = port.rts = True
    port.open()
rid = 0

def wait_ready(timeout=60):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if port.readline().decode(errors="replace").startswith("@@READY"):
            return True
    return False

def run(stmt, timeout=60):
    """'ok' | 'crash' | ('refused', message)"""
    global rid
    rid += 1
    port.reset_input_buffer()
    port.write((json.dumps({"id": rid, "statement": stmt}) + "\n").encode()); port.flush()
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        line = port.readline().decode(errors="replace").rstrip()
        if not line:
            continue
        if line.startswith("@@READY") or "rst:" in line or "Guru" in line or "abort()" in line:
            if not line.startswith("@@READY"):
                wait_ready()
            return "crash"
        if line.startswith("@@"):
            try:
                reply = json.loads(line[2:])
            except json.JSONDecodeError:
                continue
            if reply.get("id") == rid:
                err = reply.get("error")
                return ("refused", err.splitlines()[0][:120]) if err else "ok"
    wait_ready()
    return "crash"

out = open(OUT, "a")
for name, pre, opn, core, cls, post, cap in rows:
    stmt = lambda n: pre + opn * n + core + cls * n + post
    first = run(stmt(1))
    if first != "ok":
        line = f"{name}\t{cap}\tunsupported\t0\t{first[1] if isinstance(first, tuple) else first}"
        print(line, flush=True); out.write(line + "\n"); out.flush()
        continue
    ok, bad, outcome, n = 1, None, "reaches-cap", 8
    while n <= 500:
        r = run(stmt(n))
        if r == "ok":
            ok = n
            if n == 500:
                break
            n = min(n * 2, 500)
        else:
            bad, outcome = n, ("crash" if r == "crash" else f"refused:{r[1]}")
            break
    while bad is not None and bad - ok > max(2, ok // 20):
        mid = (ok + bad) // 2
        r = run(stmt(mid))
        if r == "ok":
            ok = mid
        else:
            bad = mid
            if r != "crash":
                outcome = f"refused:{r[1]}"
    line = f"{name}\t{cap}\t{outcome}\t{ok}\t{'' if bad is None else bad}"
    print(line, flush=True); out.write(line + "\n"); out.flush()

#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.10"
# dependencies = ["pyserial>=3.5"]
# ///
"""Check one boot of relate-fw, in QEMU or on a board, from its UART.

    tools/qemu-check.py socket://localhost:5555 --boot 1
    tools/qemu-check.py /dev/cu.usbmodem5D280885321 --boot 3

Connects (retrying while QEMU starts), reads the boot until `@@READY`, and
fails on:
  - any `RESULT <name>: FAIL` other than the two findings expected on
    LittleFS (it cannot open a directory; it reports inode 0 for every file);
  - a `store-persist` line that does not name boot N (`--boot N`), so a
    second run on the same flash image proves the store persisted;
  - a query that misbehaves: a read, a parameterized write, a count, and a
    statement nested past the stack budget, which must be refused with the
    budget's typed error.

Prints a summary, appends it to $GITHUB_STEP_SUMMARY when set, and exits 1
on any failure. For QEMU, start it with QEMU_WAIT=1 so the boot waits for
this script and no line is missed.
"""
import argparse, json, os, re, sys, time
import serial

EXPECTED_FAILS = {"fs-dir-open-fsync", "fs-distinct-inodes"}
BUDGET_REFUSAL = "spends the host stack budget of this build"


def connect(url, deadline):
    while True:
        try:
            if "://" in url:
                return serial.serial_for_url(url, timeout=0.5)
            port = serial.Serial()
            port.port, port.baudrate, port.timeout = url, 115200, 0.5
            port.dtr = port.rts = True  # do not reset the board
            port.open()
            return port
        except serial.SerialException:
            if time.monotonic() > deadline:
                raise
            time.sleep(1)


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("url", help="serial device or socket://host:port")
    ap.add_argument("--boot", type=int, help="expected boot number in store-persist")
    ap.add_argument("--timeout", type=float, default=600, help="seconds to wait for @@READY")
    ap.add_argument("--log", help="write every UART line of the boot and the queries to this file")
    args = ap.parse_args()

    problems, notes = [], []
    log = open(args.log, "w") if args.log else None
    port = connect(args.url, time.monotonic() + 120)
    readline = port.readline

    def logged_readline():
        raw = readline()
        if log and raw:
            log.write(raw.decode(errors="replace"))
            log.flush()
        return raw

    port.readline = logged_readline
    results, deadline, ready = {}, time.monotonic() + args.timeout, False
    while time.monotonic() < deadline:
        line = port.readline().decode(errors="replace").strip()
        if not line:
            continue
        if line.startswith("@@READY"):
            ready = True
            break
        m = re.search(r"RESULT ([\w-]+): (PASS|FAIL|INFO)\s*(.*)", line)
        if m:
            results[m.group(1)] = (m.group(2), m.group(3))
        if any(s in line for s in ("Guru Meditation", "abort()", "panic")):
            problems.append(f"boot: {line[:160]}")
    if not ready:
        problems.append(f"no @@READY within {args.timeout:.0f} s")
    for name, (status, detail) in sorted(results.items()):
        if status == "FAIL" and name not in EXPECTED_FAILS:
            problems.append(f"{name}: FAIL {detail}")
        notes.append(f"{name}: {status} {detail}".rstrip())
    for name in EXPECTED_FAILS:
        if results.get(name, ("missing",))[0] != "FAIL":
            notes.append(f"note: {name} no longer fails; drop it from EXPECTED_FAILS")
    if args.boot is not None:
        persist = results.get("store-persist", ("missing", ""))[1]
        if f"this is boot {args.boot})" not in persist:
            problems.append(f"store-persist: expected boot {args.boot}, got {persist!r}")

    rid = 0

    def ask(statement, params=None):
        nonlocal rid
        rid += 1
        body = {"id": rid, "statement": statement}
        if params:
            body["parameters"] = params
        port.reset_input_buffer()
        port.write((json.dumps(body) + "\n").encode())
        end = time.monotonic() + 60
        while time.monotonic() < end:
            line = port.readline().decode(errors="replace").strip()
            if line.startswith("@@") and not line.startswith("@@READY"):
                reply = json.loads(line[2:])
                if reply.get("id") == rid:
                    return reply
        return {"error": "no reply within 60 s"}

    if ready:
        checks = [
            ("RETURN 1 + 1 AS two", None, lambda r: r.get("rows") == [{"two": 2}]),
            ("CREATE (c:CiRun {boot: $b}) RETURN c.boot AS b", {"b": args.boot or 0},
             lambda r: r.get("rows") == [{"b": args.boot or 0}]),
            ("MATCH (c:CiRun) RETURN count(c) AS n", None,
             lambda r: not r.get("error") and r["rows"][0]["n"] >= 1),
            ("RETURN " + "(" * 60 + "1" + ")" * 60 + " AS deep", None,
             lambda r: BUDGET_REFUSAL in (r.get("error") or "")),
        ]
        for statement, params, ok in checks:
            reply = ask(statement, params)
            label = statement if len(statement) < 50 else statement[:47] + "..."
            if ok(reply):
                notes.append(f"query ok: {label}")
            else:
                problems.append(f"query {label!r}: {json.dumps(reply)[:200]}")

    summary = ["## relate-fw boot check" + (f" (boot {args.boot})" if args.boot else ""), ""]
    summary += [f"- FAIL: {p}" for p in problems] + [f"- {n}" for n in notes]
    text = "\n".join(summary)
    print(text)
    if os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as f:
            f.write(text + "\n\n")
    sys.exit(1 if problems else 0)


if __name__ == "__main__":
    main()

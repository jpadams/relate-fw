#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.10"
# dependencies = ["pyserial>=3.5"]
# ///
r"""Query the Relate store on the ESP32-S3 over its USB serial port.

    tools/cypher.py "MATCH (b:Boot) RETURN count(b) AS boots"
    tools/cypher.py --params '{"n": 3}' "RETURN \$n * 2 AS twice"
    tools/cypher.py                      # interactive; end statements with ;
    tools/cypher.py --json "RETURN 1"    # raw reply, for scripts

The firmware answers one request per line with a line starting `@@`;
everything else on the port is log output and is skipped (or shown with
--logs). Each request carries an id the reply echoes, so stray output is
never mistaken for an answer. Opening the port does not reset the board.
"""

from __future__ import annotations

import argparse
import itertools
import json
import os
import sys
import time

import serial
from serial.tools import list_ports

# USB IDs of the S3 board's serial bridges: WCH CH343/CH340, Espressif USB-JTAG.
KNOWN_IDS = {(0x1A86, 0x55D3), (0x1A86, 0x7523), (0x303A, 0x1001)}
REQUEST_IDS = itertools.count(1)


def find_port() -> str:
    env = os.environ.get("RELATE_PORT")
    if env:
        return env
    ports = [p for p in list_ports.comports() if (p.vid, p.pid) in KNOWN_IDS]
    if len(ports) == 1:
        return ports[0].device
    names = ", ".join(p.device for p in ports) or "none found"
    sys.exit(f"cannot pick the board's port ({names}); pass --port or set RELATE_PORT")


def open_port(device: str) -> serial.Serial:
    # A URL (socket://localhost:5555) reaches the firmware in QEMU, whose
    # emulated UART is a TCP socket; it has no DTR/RTS lines to manage.
    if "://" in device:
        return serial.serial_for_url(device, timeout=0.2)
    port = serial.Serial()
    port.port = device
    port.baudrate = 115200
    port.timeout = 0.2
    # The board's auto-reset circuit pulls EN low only while RTS is asserted
    # and DTR is not. Keep both asserted (pyserial's default): releasing them
    # one after the other passes through that state and resets the board.
    port.dtr = True
    port.rts = True
    port.open()
    return port


def request(port: serial.Serial, statement: str, params: dict | None,
            timeout: float, show_logs: bool) -> dict:
    rid = f"{os.getpid()}-{next(REQUEST_IDS)}"
    body = {"id": rid, "statement": statement}
    if params:
        body["parameters"] = params
    port.reset_input_buffer()
    port.write((json.dumps(body) + "\n").encode())
    port.flush()
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        raw = port.readline()
        if not raw:
            continue
        line = raw.decode(errors="replace").rstrip("\r\n")
        if line.startswith("@@READY"):
            continue
        if line.startswith("@@"):
            try:
                reply = json.loads(line[2:])
            except json.JSONDecodeError:
                continue
            if reply.get("id") == rid:
                reply.pop("id")
                return reply
            # A request the firmware could not parse as JSON (too deeply
            # nested, say) gets an error reply without our id: it is ours,
            # since one request is in flight at a time.
            if "id" not in reply and reply.get("error"):
                return reply
            if show_logs:
                print(f"[other reply] {line}", file=sys.stderr)
            continue
        if show_logs and line:
            print(f"[log] {line}", file=sys.stderr)
    return {"error": f"no reply within {timeout:.0f} s (is the firmware's serial server running?)"}


def render(reply: dict) -> str:
    if reply.get("error"):
        return f"error: {reply['error']}"
    rows = reply.get("rows", [])
    cols = reply.get("columns") or (list(rows[0].keys()) if rows and isinstance(rows[0], dict) else [])
    if not cols:
        return json.dumps(reply, indent=2)
    cells = [[json.dumps(r.get(c), ensure_ascii=False) if isinstance(r, dict) else json.dumps(r)
              for c in cols] for r in rows]
    widths = [max([len(c)] + [len(row[i]) for row in cells]) for i, c in enumerate(cols)]
    line = "+" + "+".join("-" * (w + 2) for w in widths) + "+"
    out = [line, "| " + " | ".join(c.ljust(w) for c, w in zip(cols, widths)) + " |", line]
    out += ["| " + " | ".join(v.ljust(w) for v, w in zip(row, widths)) + " |" for row in cells]
    out.append(line)
    ms = reply.get("elapsed_ms")
    out.append(f"{len(rows)} row(s)" + (f" in {ms:.1f} ms on the device" if ms is not None else ""))
    return "\n".join(out)


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("statement", nargs="?", help="Cypher to run; omit for an interactive prompt")
    ap.add_argument("--params", help="parameters as a JSON object")
    ap.add_argument("--port", help="serial device or URL such as socket://localhost:5555 for QEMU "
                                   "(default: auto-detect, or $RELATE_PORT)")
    ap.add_argument("--json", action="store_true", help="print the raw JSON reply")
    ap.add_argument("--logs", action="store_true", help="show device log lines on stderr")
    ap.add_argument("--timeout", type=float, default=30.0, help="seconds to wait for a reply")
    args = ap.parse_args()

    params = json.loads(args.params) if args.params else None
    device = args.port or find_port()
    try:
        port = open_port(device)
    except serial.SerialException as e:
        sys.exit(f"cannot open {device}: {e}")

    def run(statement: str) -> int:
        reply = request(port, statement, params, args.timeout, args.logs)
        print(json.dumps(reply) if args.json else render(reply))
        return 1 if reply.get("error") else 0

    if args.statement:
        sys.exit(run(args.statement))

    print(f"Connected to {port.port}. End each statement with ';'. Ctrl-D to quit.")
    buffer: list[str] = []
    while True:
        try:
            line = input("relate> " if not buffer else "     | ")
        except EOFError:
            print()
            return
        buffer.append(line)
        text = "\n".join(buffer).strip()
        if text.endswith(";"):
            buffer.clear()
            statement = text.rstrip(";").strip()
            if statement:
                run(statement)


if __name__ == "__main__":
    main()

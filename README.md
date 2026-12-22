# relate-fw

Test firmware that runs [Relate](https://github.com/relatedb/relate), an
embedded graph database written in Rust, on an ESP32-S3 with 16 MB of flash
and 8 MB of PSRAM (ESP32-S3-WROOM-1 N16R8). It needs the `esp32` branch of
Relate, checked out beside this folder as `../relate-esp32`
(https://github.com/jpadams/relate/tree/esp32).

On every boot it:

1. runs an in-memory smoke test (`CREATE`, `MATCH`);
2. mounts LittleFS on the `storage` partition at `/data` and probes what
   Relate's store needs from it (rename over a file, `fsync`, directory
   sync, inodes, long names);
3. opens a durable store at `/data/graph`, records one `:Boot` node per boot
   (the count shows the store survives reboots), and checks the
   single-writer lock: a second writable open, also through `/data/./graph`,
   must fail with `Error::Locked`, and a reopen after close must succeed.

Each check prints one `RESULT <name>: PASS|FAIL|INFO` line on the serial
console. Then the board serves the store over the same USB serial port
(below).

## Query the board from the command line

With the board on USB, `tools/cypher.py` sends Cypher and prints the result
(it needs [uv](https://docs.astral.sh/uv/), which fetches `pyserial` on first
run):

```sh
tools/cypher.py "MATCH (b:Boot) RETURN count(b) AS boots"
tools/cypher.py --params '{"name": "Mac"}' 'CREATE (:Client {name: $name})'
tools/cypher.py --json "MATCH (n) RETURN count(n) AS n"   # raw reply
tools/cypher.py                                           # prompt; end with ;
```

It finds the board by USB ID (or `--port`, or `RELATE_PORT`). Opening the
port does not reset the board.

The protocol is one line each way at 115200 baud, so a terminal works too
(`screen /dev/cu.usbmodem* 115200`, then type Cypher and press Enter):

- request: plain Cypher, or `{"id": ..., "statement": ..., "parameters": {...}}`
  (at most 64 KB);
- reply: `@@` followed by Relate's JSON result envelope (`columns`, `rows`,
  `error`, timings) plus `elapsed_ms`, and the request's `id` if it had one.
  `@@READY /data/graph` marks the server start. Other lines are log output.

The board's auto-reset circuit resets the chip while RTS is asserted and DTR
is not, so a client should keep both asserted (pyserial's default) rather
than release them one at a time.

## Build and flash

Needs the Espressif Rust toolchain (`espup install`), `espflash` and
`ldproxy` (`cargo install espflash ldproxy --locked`). The first build
downloads ESP-IDF v5.5.3 into `.embuild/`.

```sh
# python.org Python ships without CA certificates; ESP-IDF's tool
# downloads need them (skip if your Python has them).
export SSL_CERT_FILE=$(.embuild/espressif/python_env/idf5.5_py3.14_env/bin/python -c "import certifi; print(certifi.where())")

MCU=esp32s3 cargo build --release --target xtensa-esp32s3-espidf
espflash flash --monitor -B 921600 --flash-mode qio --chip esp32s3 \
  --partition-table partitions-s3.csv \
  target/xtensa-esp32s3-espidf/release/relate-fw
```

`--flash-mode qio` must match `sdkconfig.defaults.esp32s3`, because espflash
writes its own bootloader. The `cargo run` runner in `.cargo/config.toml`
still uses the original ESP32's `partitions.csv`, so flash the S3 with the
command above.

`--features bench` adds a filesystem micro-benchmark (`BENCH` lines,
about 1.5 s of boot time).

To start over with an empty store, erase only the storage partition:

```sh
espflash erase-region --chip esp32s3 0xC10000 0x3F0000
```

## Settings that matter

| Setting | Where | Why |
| --- | --- | --- |
| Relate runs on a 1 MiB thread with its stack in PSRAM | `src/main.rs` | `Database::open` needs ~121 KB of stack; on the 64 KB main task it overflows and corrupts another task (a reboot loop) |
| `esp_pthread_set_cfg` with PSRAM stack caps and `inherit_cfg: true` | `src/main.rs` | Relate spawns its 2 MiB query worker from the calling thread; without inheritance that stack comes from internal RAM and the first query fails with `Not enough space` |
| `esp_flash_dispatcher`, started on the main task | `src/main.rs`, `components/` | Writing flash disables the CPU cache, which ESP-IDF allows only from a task whose stack is in internal RAM |
| `WHOLE_ARCHIVE` on the dispatcher component | `components/esp_flash_dispatcher/CMakeLists.txt` | Without it, esp-idf-sys's link drops the dispatcher's `__wrap_*` functions |
| LittleFS: 4 KB cache, 512-byte reads, no mtime, memory-mapped reads | `sdkconfig.defaults.esp32s3` | Store open fell from 3.66 s to ~0.5 s; see below |
| QIO flash | `sdkconfig.defaults.esp32s3` | Faster boot (3.9 s to 3.3 s) |

LittleFS tuning, one change at a time:

| | Defaults | + 4 KB cache, 512 B reads, no mtime | + QIO flash | + mmap reads |
| --- | --- | --- | --- | --- |
| `stat` | 4.7 ms | 2.5 ms | 2.3 ms | 0.47 ms |
| rename over existing | 384 ms | 84 ms | 79 ms | 26 ms |
| store open | 3.66 s | 1.16 s | 1.16 s | 0.61 s |

With the defaults, store open time also climbed across boots (0.42, 1.79,
3.30 s). Each open rewrites a few small files; LittleFS appends each rewrite
to the directory's metadata log, which lookups scan, until compaction at
4 KB resets it. With the tuning the cycle stays between 0.40 and 0.67 s.

## Run it in QEMU (no board)

Espressif's QEMU emulates the ESP32-S3, including octal PSRAM and flash, so
the same firmware and checks run without hardware:

```sh
tools/qemu-run.sh &                      # builds, then serves on socket://localhost:5555
tools/cypher.py --port socket://localhost:5555 "MATCH (b:Boot) RETURN count(b) AS boots"
```

The header of `tools/qemu-run.sh` says how to install QEMU into the
ESP-IDF tools. A fresh flash image (an empty store) is written each run;
`KEEP_FLASH=1` keeps the previous one, and the store persists across runs.

The QEMU build applies `sdkconfig.qemu` on top of the normal settings, with
two changes the emulator needs. Without either, LittleFS reports
`Superblock 0x0 has become unwritable`:
- dual I/O flash, because QEMU ignores quad-mode page programs;
- no memory-mapped LittleFS reads, because they don't see the driver's
  writes in QEMU.

Everything else matches the board. In QEMU the boot checks all pass, the
stack budget refuses at the same depths (38 parentheses, 14 `CALL` levels),
and a flat `AND` chain overflows at about the same length (439-454 terms in
QEMU, 454-469 on the board), with the panic and reboot emulated. Timings are
not representative.

## Continuous integration

`.github/workflows/ci.yml` runs on GitHub's hosted Linux runners, on pushes
to `main`, pull requests, manually and nightly:

- **firmware:** builds the device firmware, reports its size against the
  12 MB app partition, and uploads the flashable 16 MB image.
- **qemu:** builds the QEMU variant and runs `tools/qemu-check.py` on two
  boots: a fresh store, then the same image, to prove the store persisted.
  It then runs `tools/stack_probe.py` over every construct in Relate's
  recursion inventory, and fails if any overflows the stack. The UART logs
  are uploaded.

Relate comes from `jpadams/relate` at the commit in `RELATE_REF`, checked out
beside this repository as `../relate-esp32`. Bump that file to test a newer
Relate. `tools/qemu-check.py` also works against a board over USB serial.

## Nesting limits on the device

Relate refuses statements nested deeper than the device's stack allows,
with `maximum nesting depth exceeded: this statement's nesting spends the
host stack budget of this build`: about 38 levels of expression nesting
(parentheses, `CASE`, lists, maps), 24 pattern comprehensions, 14 to 15
`CALL`/`WHEN`/`FOREACH` bodies and 10 `EXISTS`/`COUNT`/`COLLECT` bodies.
The budget was sized from `tools/stack_probe.py` runs on this firmware;
the measurements live in the Relate branch
(`relate-parser/tests/espidf-stack-measurements.tsv`).

Not covered by that limit: very long flat `AND` or `+` chains (about 450
terms) still overflow the stack and reboot the board.

## Contents

- `src/main.rs`: the tests and the serial query server.
- `tools/cypher.py`: the Mac-side client.
- `tools/stack_probe.py`: measures how deeply each nested Cypher construct
  can go on the device before the stack overflows (see below); takes a
  serial port or `socket://` URL.
- `tools/qemu-run.sh` and `sdkconfig.qemu`: build and run the firmware in
  QEMU.
- `tools/qemu-check.py`: checks one boot from its UART (QEMU or a board).
- `.github/workflows/ci.yml`, `.github/actions/setup/`: CI; `RELATE_REF`:
  the Relate commit CI builds against.
- `src/littlefs.h`, `src/flash_dispatcher.h`: headers for the Rust bindings
  esp-idf-sys generates (`esp_idf_sys::littlefs`, `esp_idf_sys::flash_dispatcher`).
- `components/esp_flash_dispatcher/`: Espressif's component (Apache-2.0,
  idf-extra-components `c7e5992f`, v1.0.3), changed only to add `WHOLE_ARCHIVE`.
- `components_esp32s3.lock`: pins `joltwallet/littlefs` 1.23.4.
- `partitions-s3.csv`: 12 MB app, 3.9 MB LittleFS `storage` partition.

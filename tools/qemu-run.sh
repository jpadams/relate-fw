#!/bin/sh
# Build relate-fw for Espressif's QEMU and run it, with the emulated UART on
# a TCP port: then `tools/cypher.py --port socket://localhost:5555 ...`.
#
#   tools/qemu-run.sh                  # fresh flash image: an empty store
#   KEEP_FLASH=1 tools/qemu-run.sh     # keep the previous image and store
#   QEMU_UART_PORT=6000 tools/qemu-run.sh
#   SKIP_BUILD=1 tools/qemu-run.sh     # run the last build (CI restarts)
#   QEMU_WAIT=1 tools/qemu-run.sh      # hold the CPU until a client connects,
#                                      # so it sees every boot line (CI)
#
# Needs a normal relate-fw build once (for .embuild's ESP-IDF and tools) and
# Espressif's QEMU in those tools:
#   IDF_TOOLS_PATH=$PWD/.embuild/espressif .embuild/espressif/python_env/idf5.5_py3.14_env/bin/python \
#     .embuild/espressif/esp-idf/v5.5.3/tools/idf_tools.py install qemu-xtensa
# On macOS QEMU also needs: brew install libgcrypt glib pixman sdl2 libslirp
set -eu
cd "$(dirname "$0")/.."

IDF=.embuild/espressif
PORT=${QEMU_UART_PORT:-5555}
OUT=target-qemu/qemu
PY=$(ls "$IDF"/python_env/*/bin/python | head -1)

if [ "${SKIP_BUILD:-0}" != 1 ]; then
  ESP_IDF_SDKCONFIG_DEFAULTS="sdkconfig.defaults;sdkconfig.qemu" MCU=esp32s3 \
    cargo build --release --target xtensa-esp32s3-espidf --target-dir target-qemu
fi

mkdir -p "$OUT"
if [ "${KEEP_FLASH:-0}" != 1 ] || [ ! -f "$OUT/flash.bin" ]; then
  # DIO, not QIO: QEMU's flash model ignores quad-mode page programs (sdkconfig.qemu).
  espflash save-image --chip esp32s3 --merge --flash-size 16mb --flash-mode dio \
    --partition-table partitions-s3.csv \
    target-qemu/xtensa-esp32s3-espidf/release/relate-fw "$OUT/flash.bin"
fi

# The default ESP32-S3 eFuse image, as ESP-IDF's own `idf.py qemu` writes it.
"$PY" - "$IDF/esp-idf" "$OUT/efuse.bin" <<'PYEOF'
import binascii, glob, pathlib, re, sys
src = pathlib.Path(sorted(glob.glob(sys.argv[1] + "/*/tools/idf_py_actions/qemu_ext.py"))[-1]).read_text()
block = src[src.index("'esp32s3': QemuTarget("):]
start = block.index("binascii.unhexlify(")
block = block[start:block.index("),", start)]
pathlib.Path(sys.argv[2]).write_bytes(binascii.unhexlify("".join(re.findall(r"'([0-9a-f]+)'", block))))
PYEOF

QEMU=$(find "$IDF/tools/qemu-xtensa" -name qemu-system-xtensa -type f 2>/dev/null | head -1)
[ -n "$QEMU" ] || { echo "qemu-system-xtensa not found: install it with idf_tools.py (see the header)" >&2; exit 1; }

WAIT=nowait
[ "${QEMU_WAIT:-0}" = 1 ] && WAIT=wait
echo "relate-fw in QEMU: UART on socket://localhost:$PORT (Ctrl-C to stop)" >&2
exec "$QEMU" -M esp32s3 -m 8M -display none \
  -serial "tcp:localhost:$PORT,server,$WAIT" \
  -drive "file=$OUT/flash.bin,if=mtd,format=raw" \
  -drive "file=$OUT/efuse.bin,if=none,format=raw,id=efuse" \
  -global driver=nvram.esp32s3.efuse,property=drive,value=efuse \
  -global driver=timer.esp32s3.timg,property=wdt_disable,value=true \
  -global driver=ssi_psram,property=is_octal,value=true \
  -nic user,model=open_eth

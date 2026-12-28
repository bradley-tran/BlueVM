#!/bin/bash
# Run as root on a disposable Debian Xfce RAW clone with packages cached.
set -euo pipefail
export LC_ALL=C DEBIAN_FRONTEND=noninteractive
command -v fio >/dev/null
work=$(mktemp -d /var/tmp/bluevm-bench.XXXXXXXX)
trap 'rm -f "$work/disk" "$work/fio.json" "$work/install.log"; rmdir "$work"' EXIT
for pkg in build-essential cmake ninja-build; do
    if dpkg-query -W -f='${db:Status-Status}' "$pkg" 2>/dev/null | grep -qx installed; then
        echo "$pkg already installed. Start with a fresh test clone." >&2
        exit 1
    fi
done
sync
start=$(date +%s%N)
apt-get -q -y --no-download --no-install-recommends install build-essential cmake ninja-build \
    >"$work/install.log" 2>&1 || { cat "$work/install.log" >&2; exit 1; }
sync
echo "install_ms=$(( ($(date +%s%N) - start) / 1000000 ))"
fio --eta=never --output-format=json --output="$work/fio.json" \
    --filename="$work/disk" --size=256m --direct=1 --ioengine=libaio \
    --time_based --runtime=4 --stonewall --end_fsync=1 \
    --name=sequential --rw=write --bs=128k --iodepth=16 --iodepth_batch_submit=16 --iodepth_batch_complete_min=16 \
    --name=random --rw=randwrite --bs=4k --iodepth=16 --iodepth_batch_submit=16 --iodepth_batch_complete_min=16 \
    --name=single --rw=randwrite --bs=4k --iodepth=1 \
    --name=flush --rw=randwrite --bs=4k --iodepth=1 --fsync=1
python3 - "$work/fio.json" <<'PY'
import json, sys
with open(sys.argv[1]) as f:
    for job in json.load(f)["jobs"]:
        if job["error"]:
            raise SystemExit(job["error"])
        write = job["write"]
        print(job["jobname"], "MiB/s", round(write["bw_bytes"]/2**20, 2),
              "IOPS", round(write["iops"], 2), "write_us", round(write["lat_ns"]["mean"]/1000, 2),
              "sync_us", round(job["sync"]["lat_ns"]["mean"]/1000, 2))
PY

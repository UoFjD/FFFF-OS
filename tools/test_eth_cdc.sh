#!/usr/bin/env bash
# Ethernet CDC / queue regression suite.
# Compiles and runs the configuration/statistics CDC mailbox test, the generic
# resettable mailbox stress test, and the dual-clock packet queue randomized
# test over multiple clock ratios and phases.
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ -z "${VERILATOR:-}" ]]; then
    # shellcheck disable=SC1091
    source tools/env.sh
fi

OUT=build/cdc-eth/tests
LOGS="$OUT/logs"
mkdir -p "$LOGS"

COMMON_FLAGS=(
    --binary -j 4 --timing --assert
    -Wno-TIMESCALEMOD -Wno-ZERODLY -Wno-PINCONNECTEMPTY
)

compile_top() {
    "$VERILATOR" "${COMMON_FLAGS[@]}" --top-module eth_minisys_cdc_tb \
        -Mdir "$OUT/top" \
        rtl/minieth-1g/eth_crc32.sv \
        rtl/eth-1g/eth_cdc.sv \
        rtl/eth-1g/eth_rx_checksum.sv \
        rtl/eth-1g/eth_mac.sv \
        rtl/eth-1g/eth_packet_queue_mtu1500.sv \
        rtl/eth-1g/eth_rmii_bridge.sv \
        rtl/eth-1g/eth_mdio.sv \
        rtl/eth-1g/eth_minisys_top.sv \
        rtl/eth-1g/tb/eth_minisys_cdc_tb.sv \
        > "$LOGS/compile_top.log" 2>&1
}

compile_cdc() {
    "$VERILATOR" "${COMMON_FLAGS[@]}" --top-module eth_cdc_tb \
        -Mdir "$OUT/cdc" \
        rtl/eth-1g/eth_cdc.sv \
        rtl/eth-1g/tb/eth_cdc_tb.sv \
        > "$LOGS/compile_cdc.log" 2>&1
}

compile_queue() {
    "$VERILATOR" "${COMMON_FLAGS[@]}" --top-module eth_queue_cdc_tb \
        -Mdir "$OUT/queue" \
        rtl/eth-1g/eth_packet_queue_mtu1500.sv \
        rtl/eth-1g/tb/eth_queue_cdc_tb.sv \
        > "$LOGS/compile_queue.log" 2>&1
}

PASS_COUNT=0
FAIL_COUNT=0

run_case() {
    local name="$1"; shift
    local bin="$1"; shift
    local marker="$1"; shift
    if timeout 120 "$bin" "$@" > "$LOGS/${name}.log" 2>&1 \
       && grep -Fq "$marker" "$LOGS/${name}.log"; then
        echo "PASS $name"
        PASS_COUNT=$((PASS_COUNT + 1))
    else
        echo "FAIL $name (see $LOGS/${name}.log)"
        tail -n 20 "$LOGS/${name}.log" || true
        FAIL_COUNT=$((FAIL_COUNT + 1))
    fi
}

compile_top
compile_cdc
compile_queue

TOP_BIN="$OUT/top/Veth_minisys_cdc_tb"
CDC_BIN="$OUT/cdc/Veth_cdc_tb"
QUEUE_BIN="$OUT/queue/Veth_queue_cdc_tb"
TOP_MARK="ETH_MINISYS_CDC_TB ALL PASSED"
CDC_MARK="ETH_CDC_TB ALL PASSED"
QUEUE_MARK="ETH_QUEUE_CDC_TB ALL PASSED"

# Configuration/statistics CDC top regression
run_case top_9375_50_p0 "$TOP_BIN" "$TOP_MARK" \
    +CPU_HALF_PS=5333 +ETH_HALF_PS=10000 +CPU_PHASE_PS=0 +ETH_PHASE_PS=0
run_case top_9375_50_p1 "$TOP_BIN" "$TOP_MARK" \
    +CPU_HALF_PS=5333 +ETH_HALF_PS=10000 +CPU_PHASE_PS=1111 +ETH_PHASE_PS=2222
run_case top_9375_50_p2 "$TOP_BIN" "$TOP_MARK" \
    +CPU_HALF_PS=5333 +ETH_HALF_PS=10000 +CPU_PHASE_PS=2711 +ETH_PHASE_PS=931
run_case top_9091_50_p0 "$TOP_BIN" "$TOP_MARK" \
    +CPU_HALF_PS=5500 +ETH_HALF_PS=10000 +CPU_PHASE_PS=0 +ETH_PHASE_PS=0
run_case top_9091_50_p1 "$TOP_BIN" "$TOP_MARK" \
    +CPU_HALF_PS=5500 +ETH_HALF_PS=10000 +CPU_PHASE_PS=1111 +ETH_PHASE_PS=2222
run_case top_9091_50_p2 "$TOP_BIN" "$TOP_MARK" \
    +CPU_HALF_PS=5500 +ETH_HALF_PS=10000 +CPU_PHASE_PS=2711 +ETH_PHASE_PS=931
run_case top_50_9091 "$TOP_BIN" "$TOP_MARK" \
    +CPU_HALF_PS=10000 +ETH_HALF_PS=5500 +CPU_PHASE_PS=333 +ETH_PHASE_PS=1777
run_case top_100_50 "$TOP_BIN" "$TOP_MARK" \
    +CPU_HALF_PS=5000 +ETH_HALF_PS=10000 +CPU_PHASE_PS=0 +ETH_PHASE_PS=3333
run_case top_4713_11111 "$TOP_BIN" "$TOP_MARK" \
    +CPU_HALF_PS=4713 +ETH_HALF_PS=11111 +CPU_PHASE_PS=877 +ETH_PHASE_PS=4111
run_case top_50_9375 "$TOP_BIN" "$TOP_MARK" \
    +CPU_HALF_PS=10000 +ETH_HALF_PS=5333 +CPU_PHASE_PS=333 +ETH_PHASE_PS=1777
run_case top_73_121 "$TOP_BIN" "$TOP_MARK" \
    +CPU_HALF_PS=6800 +ETH_HALF_PS=12100 +CPU_PHASE_PS=2500 +ETH_PHASE_PS=4100

# Generic resettable mailbox stress (ledger/ack reset, live snapshot stream)
run_case cdc_9375_50 "$CDC_BIN" "$CDC_MARK" \
    +S_HALF_PS=5333 +D_HALF_PS=10000 +SEED=1
run_case cdc_9375_50_p1 "$CDC_BIN" "$CDC_MARK" \
    +S_HALF_PS=5333 +D_HALF_PS=10000 +S_PHASE_PS=1111 +D_PHASE_PS=2222 +SEED=2
run_case cdc_50_9375 "$CDC_BIN" "$CDC_MARK" \
    +S_HALF_PS=10000 +D_HALF_PS=5333 +S_PHASE_PS=333 +D_PHASE_PS=1777 +SEED=3
run_case cdc_9091_50 "$CDC_BIN" "$CDC_MARK" \
    +S_HALF_PS=5500 +D_HALF_PS=10000 +SEED=9
run_case cdc_9091_50_p1 "$CDC_BIN" "$CDC_MARK" \
    +S_HALF_PS=5500 +D_HALF_PS=10000 +S_PHASE_PS=1111 +D_PHASE_PS=2222 +SEED=10
run_case cdc_50_9091 "$CDC_BIN" "$CDC_MARK" \
    +S_HALF_PS=10000 +D_HALF_PS=5500 +S_PHASE_PS=333 +D_PHASE_PS=1777 +SEED=19
run_case cdc_100_50 "$CDC_BIN" "$CDC_MARK" \
    +S_HALF_PS=5000 +D_HALF_PS=10000 +S_PHASE_PS=0 +D_PHASE_PS=3333 +SEED=4
run_case cdc_73_121 "$CDC_BIN" "$CDC_MARK" \
    +S_HALF_PS=6800 +D_HALF_PS=12100 +S_PHASE_PS=2500 +D_PHASE_PS=4100 +SEED=5
run_case cdc_211_37 "$CDC_BIN" "$CDC_MARK" \
    +S_HALF_PS=2370 +D_HALF_PS=13500 +S_PHASE_PS=700 +D_PHASE_PS=5000 +SEED=6
run_case cdc_37_211 "$CDC_BIN" "$CDC_MARK" \
    +S_HALF_PS=13500 +D_HALF_PS=2370 +S_PHASE_PS=1234 +D_PHASE_PS=4321 +SEED=7
run_case cdc_725_193 "$CDC_BIN" "$CDC_MARK" \
    +S_HALF_PS=6897 +D_HALF_PS=2591 +S_PHASE_PS=999 +D_PHASE_PS=808 +SEED=8 +RANDOM_CYCLES=3000

# Dual-clock queue randomized/bidirectional stress incl. reset release skew
run_case queue_9375_50_p0 "$QUEUE_BIN" "$QUEUE_MARK" \
    +CPU_HALF_PS=5333 +ETH_HALF_PS=10000 +SEED=11
run_case queue_9375_50_p1 "$QUEUE_BIN" "$QUEUE_MARK" \
    +CPU_HALF_PS=5333 +ETH_HALF_PS=10000 +CPU_PHASE_PS=1111 +ETH_PHASE_PS=2222 +SEED=12
run_case queue_50_9375 "$QUEUE_BIN" "$QUEUE_MARK" \
    +CPU_HALF_PS=10000 +ETH_HALF_PS=5333 +CPU_PHASE_PS=333 +ETH_PHASE_PS=1777 +SEED=13
run_case queue_9091_50_p0 "$QUEUE_BIN" "$QUEUE_MARK" \
    +CPU_HALF_PS=5500 +ETH_HALF_PS=10000 +SEED=20
run_case queue_9091_50_p1 "$QUEUE_BIN" "$QUEUE_MARK" \
    +CPU_HALF_PS=5500 +ETH_HALF_PS=10000 +CPU_PHASE_PS=1111 +ETH_PHASE_PS=2222 +SEED=21
run_case queue_50_9091 "$QUEUE_BIN" "$QUEUE_MARK" \
    +CPU_HALF_PS=10000 +ETH_HALF_PS=5500 +CPU_PHASE_PS=333 +ETH_PHASE_PS=1777 +SEED=22
run_case queue_100_50 "$QUEUE_BIN" "$QUEUE_MARK" \
    +CPU_HALF_PS=5000 +ETH_HALF_PS=10000 +CPU_PHASE_PS=0 +ETH_PHASE_PS=3333 +SEED=14
run_case queue_73_121 "$QUEUE_BIN" "$QUEUE_MARK" \
    +CPU_HALF_PS=6800 +ETH_HALF_PS=12100 +CPU_PHASE_PS=2500 +ETH_PHASE_PS=4100 +SEED=15
run_case queue_211_37 "$QUEUE_BIN" "$QUEUE_MARK" \
    +CPU_HALF_PS=2370 +ETH_HALF_PS=13500 +CPU_PHASE_PS=700 +ETH_PHASE_PS=5000 +SEED=16
run_case queue_37_211 "$QUEUE_BIN" "$QUEUE_MARK" \
    +CPU_HALF_PS=13500 +ETH_HALF_PS=2370 +CPU_PHASE_PS=1234 +ETH_PHASE_PS=4321 +SEED=17
run_case queue_725_193 "$QUEUE_BIN" "$QUEUE_MARK" \
    +CPU_HALF_PS=6897 +ETH_HALF_PS=2591 +CPU_PHASE_PS=999 +ETH_PHASE_PS=808 +SEED=18 +PHASE_CYCLES=3000

echo "ETH CDC REGRESSION: pass=$PASS_COUNT fail=$FAIL_COUNT"
if [[ $FAIL_COUNT -ne 0 ]]; then
    exit 1
fi
echo "ETH CDC REGRESSION: ALL PASSED"

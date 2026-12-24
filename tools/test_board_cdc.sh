#!/usr/bin/env bash
# Board-level CDC/control self-check.
# Compiles the real rtl/board/minisys_board_top.sv with test-only IP stubs and
# runs the independent-clock / wrong-phase regressions, then runs the required
# existing board simulations.  No Vivado, hardware, Flash or network access.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
source tools/env.sh

mkdir -p build/board_cdc

VERILATOR_FLAGS=(
    --binary -j 4 --timing --assert
    -Wall
    -Wno-TIMESCALEMOD -Wno-UNUSEDSIGNAL -Wno-PINCONNECTEMPTY
    -Wno-DECLFILENAME -Wno-UNOPTFLAT -Wno-WIDTHEXPAND -Wno-WIDTHTRUNC
    -Wno-CASEINCOMPLETE -Wno-UNSIGNED -Wno-CMPCONST -Wno-SYNCASYNCNET
    -Wno-UNDRIVEN -Wno-LATCH -Wno-MULTIDRIVEN -Wno-PROCASSINIT
    -CFLAGS -Wno-logical-op
)

RTL_FILES=(
    rtl/board/minisys_board_top.sv
    rtl/board/lan8720a_init.sv
    rtl/eth-1g/eth_mdio.sv
    rtl/soc/minisys_soc_top.sv
    rtl/spi-boot/spi_autoboot_a7.sv
    rtl/board/tb/board_ip_stubs.sv
    rtl/board/tb/minisys_board_top_tb.sv
)

echo "== compile board CDC testbench =="
verilator "${VERILATOR_FLAGS[@]}" \
    --top-module minisys_board_top_tb \
    -Mdir build/board_cdc/obj \
    "${RTL_FILES[@]}" 2>&1 | tee build/board_cdc/compile.log

for phase in 0 3700 7300; do
    log="build/board_cdc/phase_${phase}.log"
    echo "== run board CDC testbench CPU_PHASE_PS=${phase} =="
    timeout 120 build/board_cdc/obj/Vminisys_board_top_tb +CPU_PHASE_PS=${phase} \
        2>&1 | tee "${log}"
done

echo "== required regressions =="
make boot-sim 2>&1 | tee build/board_cdc/boot-sim.log
make phy-init-sim 2>&1 | tee build/board_cdc/phy-init-sim.log
make soc-sim 2>&1 | tee build/board_cdc/soc-sim.log

echo "PASS: board CDC test and required regressions"

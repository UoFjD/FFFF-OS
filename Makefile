# FFFF-OS top-level build orchestration entrypoint.
# Run inside bash after `source tools/env.sh` (or let recipes source it automatically).

SHELL := /usr/bin/env bash
PYTHON ?= python3
SCHEMA ?= config/schema.json
VARIANT ?= baseline
ifeq ($(VARIANT),baseline)
DEFAULT_SPEC ?= config/minisys.yaml
DEFAULT_PROFILE ?= minisys_v1
else ifeq ($(VARIANT),aotlookup)
DEFAULT_SPEC ?= config/minisys_aotlookup.yaml
DEFAULT_PROFILE ?= minisys_aotlookup
else
$(error Unknown VARIANT '$(VARIANT)' (expected baseline or aotlookup))
endif
SPEC ?= $(DEFAULT_SPEC)
PROFILE ?= $(DEFAULT_PROFILE)
GEN_OUT ?= build/gen/$(PROFILE)
RTL_OUT ?= build/rtl/$(VARIANT)
ifeq ($(VARIANT),baseline)
VIVADO_OOC_DIR ?= h0-ooc
VIVADO_SOC_DIR ?= h0-2-9091
VIVADO_BOARD_DIR ?= fast9091
else
VIVADO_OOC_DIR ?= h0-ooc-$(VARIANT)
VIVADO_SOC_DIR ?= h0-2-$(VARIANT)-9091
VIVADO_BOARD_DIR ?= $(VARIANT)9091
endif

.PHONY: help doctor gen check test-gen gen-baseline gen-aotlookup check-baseline check-aotlookup rtl-baseline rtl-aotlookup soc-rtl-baseline soc-rtl-aotlookup test-host eth-sim eth-rmii-sim phy-init-sim eth-top-sim boot-sim ram-sim rtl soc-rtl soc-sim board-smoke h0-ooc h0-2-soc board-probe ddr9375-probe h0-2b-board bootinfo ffsp m0-gate m1-gate m2-gate m3-gate a0-probe a0-build a0-run ddr9091-probe

help:
	@echo "FFFF-OS targets:"
	@echo "  make doctor      - Verify local toolchains and environment"
	@echo "  make gen         - Validate $(SPEC) and emit derived BSP/RTL/AOT/Vivado artifacts"
	@echo "  make check       - Fail if generated artifacts drifted from $(SPEC)"
	@echo "  make test-gen    - Run single-source-of-truth invariant & drift unit tests"
	@echo "  make gen-baseline / gen-aotlookup - Emit baseline / AOT-lookup profiles"
	@echo "  make check-baseline / check-aotlookup - Verify both generated profiles"
	@echo "  make test-host   - Run offline OS interface skeleton mock tests and reproducible FFSP/BootInfo check"
	@echo "  make eth-sim     - Run Verilator MAC + PCS regression tests"
	@echo "  make eth-rmii-sim - Run 10/100M RMII edge cases and error injection"
	@echo "  make phy-init-sim - Verify LAN8720A ID guard, BMCR reset and offline completion"
	@echo "  make eth-top-sim - Run Verilator MTU1500 eth_minisys_top subsystem testbench"
	@echo "  make boot-sim    - Run Verilator Artix-7 spi_autoboot_a7 FFSP+CRC32+AXI4 testbench"
	@echo "  make ram-sim     - Run Verilator ffff_sdp_ram_be byte-enable BRAM regression"
	@echo "  make rtl         - Elaborate single-core NaxRiscv Verilog (64K/16w I+D)"
	@echo "  make soc-rtl     - Elaborate full H0-2 MinisysSoC Verilog (64K/16w I+D)"
	@echo "  make rtl-aotlookup / soc-rtl-aotlookup - Elaborate AOT-lookup variant"
	@echo "  make board-smoke - Assemble standalone JTAG smoke and RMII simulation images"
	@echo "  make soc-sim     - Run SPI cold boot, preloaded DDR and CPU-driven RMII loopback"
	@echo "  make h0-ooc      - Run Vivado 2026.2 OOC synthesis on build/rtl/$(VARIANT)/NaxRiscv.v"
	@echo "  make h0-2-soc    - Run Vivado 2026.2 OOC synthesis on full H0-2 minisys_soc_top"
	@echo "  make ddr9091-probe - Build the 90.909 MHz full-memory DDR probe (no programming)"
	@echo "  make ddr9375-probe - Build the legacy 93.75 MHz full-memory DDR probe (no programming)"
	@echo "  make board-probe - Build standalone Minisys hardware probe bitstream (.bit)"
	@echo "  make h0-2b-board - Build full 90.909 MHz Minisys board bitstream ($(VARIANT); MIG DDR3 + MMCM + JTAG-AXI + SoC)"
	@echo "  make ffsp        - Pack build/os/ffff-os-m1.bin into verified FFSP v1 QSPI image"
	@echo "  make m0-gate     - Build Rust M0 OS and run zero-FP + QEMU -bios none gate"
	@echo "  make m1-gate     - Build Rust M1 OS + RV64GCB user ELFs and run full M1 QEMU gate"
	@echo "  make m2-gate     - Build Rust M2 OS + PageFS/host ext2/qcow2 and run full M2 QEMU gate"
	@echo "  make m3-gate     - Build M3 OS + native AOT runtime and run 512 MiB QEMU 192x192 Vanilla gate"
	@echo "  make a0-probe    - Re-verify static AOT translation on pinned 2.1.24 Headless"
	@echo "  make a0-build    - Build RV64 glibc A0 control binary + rv64_pgo_plugin.so"
	@echo "  make a0-run      - Run A0 headless map create/start/save/reload import & memory trace"

doctor:
	@bash -euo pipefail -c 'source tools/env.sh && \
		$(PYTHON) --version && \
		"$${RUSTC}" --version && \
		"$${RV_CROSS}gcc" --version | sed -n '1p' && \
		"$${ARM_CROSS}as" --version | sed -n '1p' && \
		"$$QEMU_RV" --version | sed -n '1p' && \
		"$$QEMU_SYSTEM_RV" --version | sed -n '1p' && \
		"$$QEMU_ARM" --version | sed -n '1p' && \
		"$$FFFF_SDK/qemu-tools/qemu-img" --version | sed -n '1p' && \
		"$$VERILATOR" --version && \
		mke2fs -V 2>&1 | sed -n '1p' && \
		"/usr/bin/passt" --version'

gen: $(SPEC) $(SCHEMA)
	$(PYTHON) -B -m tools.ffff_build.gen --spec $(SPEC) --schema $(SCHEMA) --out $(GEN_OUT)

check: $(SPEC) $(SCHEMA)
	$(PYTHON) -B -m tools.ffff_build.gen --spec $(SPEC) --schema $(SCHEMA) --out $(GEN_OUT) --check

gen-baseline:
	$(MAKE) gen VARIANT=baseline
gen-aotlookup:
	$(MAKE) gen VARIANT=aotlookup
check-baseline:
	$(MAKE) check VARIANT=baseline
check-aotlookup:
	$(MAKE) check VARIANT=aotlookup

test-gen:
	$(PYTHON) -B -m unittest discover -s tools/tests -v

test-host:
	@bash -euo pipefail -c 'source tools/env.sh && \
		CARGO_TARGET_DIR=$$PWD/build/host_tests/os-events "$$CARGO" test --manifest-path tools/host_tests/os-events/Cargo.toml --offline && \
		tools/host_tests/os-vm/run.sh && \
		tools/host_tests/os-filefd/run.sh && \
		tools/host_tests/os-wait/run.sh && \
		tools/host_tests/os-memory/run.sh && \
		tools/host_tests/os-shell/run.sh && \
		$(PYTHON) -B tools/host_tests/os-abi/run.py && \
		$(PYTHON) -B tools/abi_gen.py --check-source && \
		$(PYTHON) -B tools/test_reproducible_flash.py --write-dir build/test_reproducible_flash --json build/test_reproducible_flash/report.json'

eth-sim:
	@bash -euo pipefail -c 'source tools/env.sh && bash tools/test_eth.sh'

eth-rmii-sim:
	@bash -euo pipefail -c 'source tools/env.sh && verilator --binary -j 4 --timing --assert -Wall -Wno-TIMESCALEMOD -Wno-UNUSEDSIGNAL -Wno-PINCONNECTEMPTY -Wno-DECLFILENAME --top-module eth_rmii_tb -Mdir build/eth_rmii_tb rtl/minieth-1g/eth_crc32.sv rtl/eth-1g/eth_cdc.sv rtl/eth-1g/eth_rx_checksum.sv rtl/eth-1g/eth_mac.sv rtl/eth-1g/eth_packet_queue_mtu1500.sv rtl/eth-1g/eth_rmii_bridge.sv rtl/eth-1g/tb/eth_rmii_tb.sv && timeout 60 build/eth_rmii_tb/Veth_rmii_tb'

phy-init-sim:
	@bash -euo pipefail -c 'source tools/env.sh && mkdir -p build && verilator --binary -j 4 --timing --assert --top-module lan8720a_init_tb -Mdir build/lan8720a_init_tb rtl/eth-1g/eth_mdio.sv rtl/board/lan8720a_init.sv rtl/board/tb/lan8720a_init_tb.sv && timeout 30 build/lan8720a_init_tb/Vlan8720a_init_tb'

eth-top-sim:
	@bash -euo pipefail -c 'source tools/env.sh && verilator --binary -j 4 --timing --assert -Wno-TIMESCALEMOD -Wno-PINCONNECTEMPTY --top-module eth_minisys_top_tb -Mdir build/eth_minisys_top_tb rtl/minieth-1g/eth_crc32.sv rtl/eth-1g/eth_cdc.sv rtl/eth-1g/eth_rx_checksum.sv rtl/eth-1g/eth_mac.sv rtl/eth-1g/eth_packet_queue_mtu1500.sv rtl/eth-1g/eth_rmii_bridge.sv rtl/eth-1g/eth_mdio.sv rtl/eth-1g/eth_minisys_top.sv rtl/eth-1g/tb/eth_minisys_top_tb.sv && timeout 60 build/eth_minisys_top_tb/Veth_minisys_top_tb'

boot-sim:
	@bash -euo pipefail -c 'source tools/env.sh && verilator --binary -j 4 --timing --assert -Wall -Wno-UNUSEDSIGNAL -Wno-SYNCASYNCNET --top-module spi_autoboot_a7_tb -Mdir build/spi_autoboot_a7_tb rtl/spi-boot/spi_autoboot_a7.sv rtl/spi-boot/tb/spi_autoboot_a7_tb.sv && timeout 60 build/spi_autoboot_a7_tb/Vspi_autoboot_a7_tb'

ram-sim:
	@bash -euo pipefail -c 'source tools/env.sh && verilator --binary --timing --assert -Wall -j 1 --Mdir build/ffff_sdp_ram_be_tb --top-module ffff_sdp_ram_be_tb rtl/naxriscv/src/main/verilog/ffff_sdp_ram_be.sv rtl/naxriscv/tb/ffff_sdp_ram_be_tb.sv && timeout 60 build/ffff_sdp_ram_be_tb/Vffff_sdp_ram_be_tb'

rtl: gen
	@bash -euo pipefail -c 'source tools/env.sh && mkdir -p "$(RTL_OUT)" && out="$$PWD/$(RTL_OUT)" && gen="$$PWD/$(GEN_OUT)" && (cd rtl/naxriscv && FFFF_GEN_DIR="$$gen" sbt "runMain naxriscv.MinisysCore $$out")'

rtl-baseline:
	$(MAKE) rtl VARIANT=baseline
rtl-aotlookup:
	$(MAKE) rtl VARIANT=aotlookup

soc-rtl: gen
	@bash -euo pipefail -c 'source tools/env.sh && mkdir -p "$(RTL_OUT)" && out="$$PWD/$(RTL_OUT)" && gen="$$PWD/$(GEN_OUT)" && hz=$$(sed -n "s/^set FFFF_CPU_HZ //p" $(GEN_OUT)/vivado_vars.tcl) && (cd rtl/naxriscv && FFFF_GEN_DIR="$$gen" sbt "runMain naxriscv.MinisysSoCGen $$out $$hz")'

soc-rtl-baseline:
	$(MAKE) soc-rtl VARIANT=baseline
soc-rtl-aotlookup:
	$(MAKE) soc-rtl VARIANT=aotlookup

board-smoke:
	@bash -euo pipefail -c 'source tools/env.sh; mkdir -p build/board; \
		for mode in board sim cpu_paths; do \
			flags=""; src=board_smoke; arch=rv64imac; \
			if [[ $$mode == sim ]]; then flags=-DRMII_SIM; fi; \
			if [[ $$mode == cpu_paths ]]; then src=cpu_paths; arch=rv64imac_zba; fi; \
			"$${RV_CROSS}gcc" $$flags -march=$$arch -mabi=lp64 -nostdlib -nostartfiles -static -no-pie \
				-Wl,--build-id=none,--no-relax,-Ttext=0x80000000 -o build/board/$$mode.elf rtl/board/tb/$$src.S; \
			"$${RV_CROSS}objcopy" -O binary build/board/$$mode.elf build/board/$$mode.bin; \
		done'

soc-sim: board-smoke
	@bash -euo pipefail -c 'source tools/env.sh && verilator --binary -j 4 --timing -Wno-WIDTHEXPAND -Wno-WIDTHTRUNC -Wno-CASEINCOMPLETE -Wno-UNSIGNED -Wno-CMPCONST -Wno-UNOPTFLAT -Wno-PINCONNECTEMPTY -CFLAGS -Wno-logical-op -I$(GEN_OUT) --top-module minisys_soc_top_tb -Mdir build/minisys_soc_top_tb $(RTL_OUT)/MinisysSoC.v rtl/naxriscv/src/main/verilog/ffff_sdp_ram_be.sv rtl/spi-boot/spi_autoboot_a7.sv rtl/soc/uart16550.sv rtl/minieth-1g/eth_crc32.sv rtl/eth-1g/eth_cdc.sv rtl/eth-1g/eth_rx_checksum.sv rtl/eth-1g/eth_mac.sv rtl/eth-1g/eth_packet_queue_mtu1500.sv rtl/eth-1g/eth_rmii_bridge.sv rtl/eth-1g/eth_mdio.sv rtl/eth-1g/eth_minisys_top.sv rtl/soc/minisys_soc_top.sv rtl/soc/tb/minisys_soc_top_tb.sv'
	@timeout 60 build/minisys_soc_top_tb/Vminisys_soc_top_tb
	@timeout 60 build/minisys_soc_top_tb/Vminisys_soc_top_tb +jtag
	@timeout 60 build/minisys_soc_top_tb/Vminisys_soc_top_tb +jtag +image=build/board/sim.bin
	@timeout 60 build/minisys_soc_top_tb/Vminisys_soc_top_tb +jtag +image=build/board/cpu_paths.bin

h0-ooc:
	@bash -euo pipefail -c 'mkdir -p build/vivado/$(VIVADO_OOC_DIR) && source ~/.bashrc.d/vivado.sh && (cd build/vivado/$(VIVADO_OOC_DIR) && FFFF_VIVADO_VARIANT=$(VARIANT) vivado -mode batch -journal vivado.jou -log vivado.log -source ../../../tools/vivado/ooc_naxriscv.tcl)'

h0-2-soc: soc-rtl
	@bash -euo pipefail -c 'mkdir -p build/vivado/$(VIVADO_SOC_DIR) && source ~/.bashrc.d/vivado.sh && (cd build/vivado/$(VIVADO_SOC_DIR) && FFFF_VIVADO_VARIANT=$(VARIANT) vivado -mode batch -nojournal -log vivado.log -source ../../../tools/vivado/ooc_minisys_soc.tcl)'

ddr9091-probe:
	@bash -euo pipefail -c 'mkdir -p build/vivado/ddr9091 && source ~/.bashrc.d/vivado.sh && (cd build/vivado/ddr9091 && vivado -mode batch -source ../../../tools/vivado/build_ddr9091.tcl)'

ddr9375-probe:
	@bash -euo pipefail -c 'mkdir -p build/vivado/ddr9375 && source ~/.bashrc.d/vivado.sh && (cd build/vivado/ddr9375 && vivado -mode batch -source ../../../tools/vivado/build_ddr9375.tcl)'

board-probe:
	@bash -euo pipefail -c 'mkdir -p build/vivado/board-probe && source ~/.bashrc.d/vivado.sh && (cd build/vivado/board-probe && vivado -mode batch -nojournal -log vivado.log -source ../../../tools/vivado/build_board_probe.tcl)'

h0-2b-board: soc-rtl
	@bash -euo pipefail -c 'mkdir -p build/vivado/$(VIVADO_BOARD_DIR) && source ~/.bashrc.d/vivado.sh && (cd build/vivado/$(VIVADO_BOARD_DIR) && FFFF_VIVADO_VARIANT=$(VARIANT) vivado -mode batch -nojournal -log vivado.log -source ../../../tools/vivado/build_minisys_board.tcl)'

bootinfo: gen
	$(PYTHON) -B tools/build_bootinfo.py --spec $(SPEC) -o build/os/bootinfo.bin

ffsp: gen bootinfo
	$(PYTHON) -B tools/build_ffsp.py --spec $(SPEC) --part ffff_os:build/os/ffff-os-m1.bin@0x80000000 --part bootinfo:build/os/bootinfo.bin@0x801FF000 -o build/os/ffff-os-m1.ffsp.bin

m0-gate: gen
	@bash -euo pipefail -c 'source tools/env.sh && $(PYTHON) -B tools/m0_gate.py'

m1-gate: gen
	@bash -euo pipefail -c 'source tools/env.sh && $(PYTHON) -B tools/m1_gate.py'

m2-gate: gen
	@bash -euo pipefail -c 'source tools/env.sh && $(PYTHON) -B tools/m2_gate.py'

m3-gate: gen
	@bash -euo pipefail -c 'source tools/env.sh && $(PYTHON) -B tools/m3_gate.py --stage full'

a0-probe:
	@bash -euo pipefail -c 'source tools/env.sh && make -C aot -j1 all BUILD="$$PWD/build/aot" CAPSTONE_INCLUDE="$$CAPSTONE_INCLUDE" CAPSTONE_LIB="$$CAPSTONE_LIB" && $(PYTHON) -B tools/probe_headless.py'

a0-build:
	@bash -euo pipefail -c 'source tools/env.sh && $(PYTHON) -B tools/a0_headless.py build'

a0-run:
	@bash -euo pipefail -c 'source tools/env.sh && $(PYTHON) -B tools/a0_headless.py run'

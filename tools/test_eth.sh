#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p build
for top in eth_mac_tb tb_eth_tx_pcs_rx; do
  out=build/$top
  sources=(rtl/minieth-1g/{eth_crc32,eth_1000basex_sgmii_pcs}.sv)
  if [[ $top == eth_mac_tb ]]; then
    sources+=(rtl/eth-1g/{eth_mac,eth_rx_checksum,tb/eth_mac_tb}.sv)
    marker='PASS SGMII 100M MAC loopback'
  else
    sources+=(rtl/minieth-1g/{eth_diag_gen_mon,tb/tb_eth_tx_pcs_rx}.sv)
    marker='ALL TESTS PASSED'
  fi
  "${VERILATOR:-verilator}" --binary --timing --assert -j 1 -Wno-fatal --Mdir "$out" --top-module "$top" "${sources[@]}"
  timeout 60 "$out/V$top" | tee "$out/simulation.txt"
  grep -Fq "$marker" "$out/simulation.txt"
done

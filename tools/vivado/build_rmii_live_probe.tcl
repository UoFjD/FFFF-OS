set root [file normalize [file join [file dirname [info script]] ../..]]
read_verilog -sv $root/rtl/minieth-1g/eth_crc32.sv
foreach module {eth_cdc eth_rx_checksum eth_mac eth_rmii_bridge eth_mdio} {
    read_verilog -sv $root/rtl/eth-1g/$module.sv
}
read_verilog -sv $root/rtl/board/rmii_live_probe.sv
read_xdc $root/tools/vivado/rmii_live_probe.xdc
synth_design -top rmii_live_probe -part xc7a100tfgg484-1
opt_design
place_design
route_design
report_timing_summary -file timing.rpt
report_io -file io.rpt
write_bitstream -force rmii_live_probe.bit

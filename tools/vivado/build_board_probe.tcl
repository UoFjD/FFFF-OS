# Build Minisys IV3.2 Hardware Probe v3 bitstream (1.5 V MIG DDR3-800 + LAN8720A RMII/MDIO + QSPI)
# Run inside build/vivado/board-probe/

set_param general.maxThreads 4

set script_dir [file dirname [file normalize [info script]]]
set repo_root  [file normalize [file join $script_dir .. ..]]
set out_dir    [file join $repo_root build vivado board-probe]
set part_name  "xc7a100tfgg484-1"

file mkdir $out_dir
create_project -force minisys_probe [file join $out_dir proj] -part $part_name

# 1. clk_wiz_probe (100 MHz Y18 -> 100 MHz sys, 200 MHz MIG, 50 MHz RMII, 50 MHz +45deg PHY REFCLK)
create_ip -name clk_wiz -vendor xilinx.com -library ip -version 6.0 -module_name clk_wiz_probe
set_property -dict [list \
    CONFIG.PRIM_IN_FREQ {100.000} \
    CONFIG.CLKOUT1_USED {true} CONFIG.CLKOUT1_REQUESTED_OUT_FREQ {100.000} \
    CONFIG.CLKOUT2_USED {true} CONFIG.CLKOUT2_REQUESTED_OUT_FREQ {200.000} \
    CONFIG.CLKOUT3_USED {true} CONFIG.CLKOUT3_REQUESTED_OUT_FREQ {50.000} \
    CONFIG.CLKOUT4_USED {true} CONFIG.CLKOUT4_REQUESTED_OUT_FREQ {50.000} CONFIG.CLKOUT4_REQUESTED_PHASE {45.000} \
    CONFIG.USE_LOCKED {true} \
    CONFIG.USE_RESET {true} \
] [get_ips clk_wiz_probe]

# 2. mig_ddr3_1v5 (1.5 V SSTL15 DDR3-800 400 MHz, 4:1 -> ui_clk = 100.000 MHz, 64-bit AXI4)
create_ip -name mig_7series -vendor xilinx.com -library ip -version 4.2 -module_name mig_ddr3_1v5
set_property -dict [list \
    CONFIG.XML_INPUT_FILE [file join $script_dir mig_minisys_ddr3_1v5.prj] \
] [get_ips mig_ddr3_1v5]

generate_target all [get_ips {clk_wiz_probe mig_ddr3_1v5}]
synth_ip [get_ips {clk_wiz_probe mig_ddr3_1v5}]

add_files -norecurse [list \
    [file join $repo_root rtl eth-1g eth_mdio.sv] \
    [file join $repo_root rtl board minisys_board_probe.sv] \
]
add_files -fileset constrs_1 -norecurse [file join $script_dir minisys_board_probe.xdc]
set_property top minisys_board_probe [current_fileset]

launch_runs synth_1 -jobs 4
wait_on_run synth_1
if {[get_property PROGRESS [get_runs synth_1]] ne "100%"} {
    error "synth_1 failed!"
}

launch_runs impl_1 -to_step write_bitstream -jobs 4
wait_on_run impl_1
if {[get_property PROGRESS [get_runs impl_1]] ne "100%"} {
    error "impl_1 failed!"
}

open_run impl_1
report_utilization -file [file join $out_dir utilization.rpt]
report_timing_summary -delay_type min_max -max_paths 5 -file [file join $out_dir timing_summary.rpt]
file copy -force [file join $out_dir proj minisys_probe.runs impl_1 minisys_board_probe.bit] [file join $out_dir minisys_board_probe.bit]

puts "INFO: Minisys hardware probe v2 bitstream built -> [file join $out_dir minisys_board_probe.bit]"
exit 0

# Full Vivado 2026.2 Board-Level Build (Synth + Opt + Place + PhysOpt + Route + Bitstream)
# Target: EDK-A7-Minisys-IV3.2-100T (xc7a100tfgg484-1)
# Top: minisys_board_top (64K/16w NaxRiscv + MIG DDR3-727 + RMII + JTAG-AXI + spi_autoboot_a7 + ETH)
# Variant selection: optional argv[0] or FFFF_VIVADO_VARIANT (baseline|aotlookup).
# Run inside build/vivado/fast9091/ (baseline) or build/vivado/aotlookup9091/ (aotlookup).

set script_dir [file dirname [file normalize [info script]]]
set repo_root  [file normalize [file join $script_dir .. ..]]

set variant "baseline"
if {[info exists ::env(FFFF_VIVADO_VARIANT)] && $::env(FFFF_VIVADO_VARIANT) ne ""} {
    set variant $::env(FFFF_VIVADO_VARIANT)
}
if {$argc >= 1} {
    set variant [lindex $argv 0]
}
if {$variant eq "baseline"} {
    set profile  "minisys_v1"
    set out_name "fast9091"
} elseif {$variant eq "aotlookup"} {
    set profile  "minisys_aotlookup"
    set out_name "aotlookup9091"
} else {
    error "Unknown Variant '$variant' (expected baseline or aotlookup)"
}

source [file join $repo_root build gen $profile vivado_vars.tcl]
if {$FFFF_VARIANT ne $variant} {
    error "vivado_vars.tcl variant '$FFFF_VARIANT' does not match requested '$variant'"
}
set out_dir [file join $repo_root build vivado $out_name]
set stem    $FFFF_BITSTREAM_STEM
set part_name $FFFF_PART
if {$FFFF_CPU_HZ != 90909091 || $FFFF_ETH_HZ != 50000000} {error "Expected 90.909 MHz UI and 50 MHz RMII"}
set soc_rtl [file join $repo_root $FFFF_RTL_DIR MinisysSoC.v]
if {![file exists $soc_rtl]} {error "Missing generated SoC RTL: $soc_rtl"}

set max_threads 4
if {[info exists ::env(FFFF_VIVADO_MAX_THREADS)]} {
    set max_threads $::env(FFFF_VIVADO_MAX_THREADS)
}
set_param general.maxThreads $max_threads

set synth_directive "PerformanceOptimized"
if {[info exists ::env(FFFF_SYNTH_DIRECTIVE)] && $::env(FFFF_SYNTH_DIRECTIVE) ne ""} {
    set synth_directive $::env(FFFF_SYNTH_DIRECTIVE)
}
set impl_strategy "Performance_ExtraTimingOpt"
if {[info exists ::env(FFFF_IMPL_STRATEGY)] && $::env(FFFF_IMPL_STRATEGY) ne ""} {
    set impl_strategy $::env(FFFF_IMPL_STRATEGY)
}
puts "INFO: variant=$variant profile=$FFFF_PROFILE rtl=$soc_rtl"
puts "INFO: out_dir=$out_dir stem=$stem max_threads=$max_threads synth_directive=$synth_directive impl_strategy=$impl_strategy"

file mkdir $out_dir
create_project -force minisys_board [file join $out_dir proj] -part $part_name

# 1. Use the same clock generator as the full-memory hardware probe.
source [file join $script_dir clocks_ddr9091.tcl]
create_ddr9091_clocks clk_wiz_minisys

# 2. Generate mig_ddr3_1v5 (MT41K256M16XX-125, 512 MiB x16 DDR3-727, ui_clk=90.909 MHz, 64-bit AXI4)
create_ip -name mig_7series -vendor xilinx.com -library ip -version 4.2 -module_name mig_ddr3_1v5
set_property -dict [list \
    CONFIG.XML_INPUT_FILE [file join $script_dir mig_ddr9091.prj] \
] [get_ips mig_ddr3_1v5]

# 3. Local JTAG boot selection, reset and board status (no external pins).
create_ip -name vio -vendor xilinx.com -library ip -version 3.0 -module_name boot_vio
set_property -dict [list CONFIG.C_NUM_PROBE_IN {1} CONFIG.C_NUM_PROBE_OUT {1} CONFIG.C_PROBE_OUT0_WIDTH {3} CONFIG.C_PROBE_IN0_WIDTH {32}] [get_ips boot_vio]

# 4. Generate jtag_axi_ddr (64-bit AXI4 JTAG master for fast DDR3 OS upload)
create_ip -name jtag_axi -vendor xilinx.com -library ip -version 1.2 -module_name jtag_axi_ddr
set_property -dict [list \
    CONFIG.PROTOCOL {0} \
    CONFIG.M_AXI_DATA_WIDTH {64} \
    CONFIG.M_AXI_ADDR_WIDTH {32} \
    CONFIG.M_AXI_ID_WIDTH {1} \
] [get_ips jtag_axi_ddr]

generate_target all [get_ips {clk_wiz_minisys mig_ddr3_1v5 boot_vio jtag_axi_ddr}]
# launch_runs synth_1 schedules the required OOC IP jobs in project mode.

# 5. Add RTL & Board XDC
add_files -norecurse [list \
    $soc_rtl \
    [file join $repo_root rtl naxriscv src main verilog ffff_sdp_ram_be.sv] \
    [file join $repo_root rtl spi-boot spi_autoboot_a7.sv] \
    [file join $repo_root rtl soc uart16550.sv] \
    [file join $repo_root rtl minieth-1g eth_crc32.sv] \
    [file join $repo_root rtl eth-1g eth_rmii_bridge.sv] \
    [file join $repo_root rtl eth-1g eth_cdc.sv] \
    [file join $repo_root rtl eth-1g eth_rx_checksum.sv] \
    [file join $repo_root rtl eth-1g eth_mac.sv] \
    [file join $repo_root rtl eth-1g eth_packet_queue_mtu1500.sv] \
    [file join $repo_root rtl eth-1g eth_mdio.sv] \
    [file join $repo_root rtl eth-1g eth_minisys_top.sv] \
    [file join $repo_root rtl soc minisys_soc_top.sv] \
    [file join $repo_root rtl board lan8720a_init.sv] \
    [file join $repo_root rtl board minisys_board_top.sv] \
]
add_files -fileset constrs_1 -norecurse [file join $script_dir minisys_board.xdc]
set cdc_file [file join $script_dir minisys_cdc.xdc]
add_files -fileset constrs_1 -norecurse $cdc_file
set_property USED_IN_SYNTHESIS false [get_files $cdc_file]
set_property PROCESSING_ORDER LATE [get_files $cdc_file]
set fp_file [file join $script_dir minisys_floorplan_9091.xdc]
add_files -fileset constrs_1 -norecurse $fp_file
set_property USED_IN_SYNTHESIS false [get_files $fp_file]
set_property top minisys_board_top [current_fileset]
set_property generic [list TOC_FLASH_ADDR=$FFFF_TOC_ADDR FLASH_SIZE_BYTES=$FFFF_FLASH_WINDOW] [current_fileset]

# 6. Full Synthesis + Implementation (Opt -> Place -> PhysOpt -> Route -> Bitstream)
set_property STEPS.SYNTH_DESIGN.ARGS.DIRECTIVE $synth_directive [get_runs synth_1]
launch_runs synth_1 -jobs $max_threads
wait_on_run synth_1
if {[get_property PROGRESS [get_runs synth_1]] ne "100%"} {
    error "synth_1 failed!"
}

set_property strategy $impl_strategy [get_runs impl_1]
set_property STEPS.POST_ROUTE_PHYS_OPT_DESIGN.IS_ENABLED true [get_runs impl_1]
launch_runs impl_1 -to_step write_bitstream -jobs $max_threads
wait_on_run impl_1
if {[get_property PROGRESS [get_runs impl_1]] ne "100%"} {
    error "impl_1 failed!"
}

open_run impl_1
set worst_setup_slack [get_property SLACK [get_timing_paths -max_paths 1 -nworst 1 -setup]]
puts "INFO: Post-impl_1 WNS = ${worst_setup_slack} ns"
if {$worst_setup_slack ne "" && $worst_setup_slack < 0.0} {
    puts "INFO: Running post-route TNS cleanup closure pass..."
    phys_opt_design -directive AggressiveExplore
    phys_opt_design -directive AggressiveFanoutOpt
    route_design -directive NoTimingRelaxation -tns_cleanup
    phys_opt_design -directive AggressiveExplore
}

report_utilization -file [file join $out_dir utilization.rpt]
report_utilization -hierarchical -hierarchical_depth 3 -file [file join $out_dir utilization_hier.rpt]
report_timing_summary -delay_type min_max -max_paths 10 -file [file join $out_dir timing_summary.rpt]
report_timing -delay_type max -max_paths 20 -file [file join $out_dir critical_paths.rpt]
report_io -file [file join $out_dir io.rpt]
report_bus_skew -file [file join $out_dir skew.rpt]
report_timing -from [get_ports {eth_crs_dv eth_rx_er eth_rxd[*]}] -delay_type min_max -max_paths 4 -file [file join $out_dir rx.rpt]
report_timing -to [get_ports {eth_tx_en eth_txd[*]}] -delay_type min_max -max_paths 3 -file [file join $out_dir tx.rpt]
report_clock_interaction -file [file join $out_dir clocks.rpt]
report_route_status -file [file join $out_dir route.rpt]
report_cdc -file [file join $out_dir cdc.rpt]
report_drc -file [file join $out_dir drc.rpt]
write_debug_probes -force [file join $out_dir ${stem}.ltx]
write_checkpoint -force [file join $out_dir ${stem}.dcp]

if {![regexp {All user specified timing constraints are met} [report_timing_summary -return_string]]} {
    error "Routed board does not meet timing; do not program (see [file join $out_dir timing_summary.rpt])"
}

write_bitstream -force [file join $out_dir ${stem}.bit]
if {[file size [file join $out_dir ${stem}.bit]] > $FFFF_TOC_ADDR} {
    error "FPGA configuration overlaps FFSP table"
}
puts "INFO: Full Minisys board P&R + bitstream completed -> [file join $out_dir ${stem}.bit]"
exit 0

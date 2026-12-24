# Out-of-Context (OOC) Vivado 2026.2 synthesis for full H0-2 MinisysSoC (minisys_soc_top)
# Target: xc7a100tfgg484-1 (Minisys IV3.2), 90.909 MHz CPU/SoC + 50 MHz RMII
# Variant selection: optional argv[0] (synth directive) or FFFF_VIVADO_VARIANT.

set script_dir [file dirname [file normalize [info script]]]
set repo_root  [file normalize [file join $script_dir .. ..]]

set variant "baseline"
if {[info exists ::env(FFFF_VIVADO_VARIANT)] && $::env(FFFF_VIVADO_VARIANT) ne ""} {
    set variant $::env(FFFF_VIVADO_VARIANT)
}
if {$variant eq "baseline"} {
    set profile  "minisys_v1"
    set out_name "h0-2-9091"
} elseif {$variant eq "aotlookup"} {
    set profile  "minisys_aotlookup"
    set out_name "h0-2-aotlookup-9091"
} else {
    error "Unknown Variant '$variant' (expected baseline or aotlookup)"
}

source [file join $repo_root build gen $profile vivado_vars.tcl]
if {$FFFF_VARIANT ne $variant} {
    error "vivado_vars.tcl variant '$FFFF_VARIANT' does not match requested '$variant'"
}
set out_dir    [file join $repo_root build vivado $out_name]
set xdc_file   [file join $script_dir ooc_minisys_soc.xdc]
set part_name  $FFFF_PART
if {$FFFF_CPU_HZ != 90909091 || $FFFF_ETH_HZ != 50000000} {error "Expected 90.909 MHz UI and 50 MHz RMII"}
set soc_rtl    [file join $repo_root $FFFF_RTL_DIR MinisysSoC.v]
if {![file exists $soc_rtl]} {error "Missing generated SoC RTL: $soc_rtl"}
set directive  [expr {$variant eq "aotlookup" ? "PerformanceOptimized" : "Default"}]
if {[info exists ::env(FFFF_SYNTH_DIRECTIVE)] && $::env(FFFF_SYNTH_DIRECTIVE) ne ""} {
    set directive $::env(FFFF_SYNTH_DIRECTIVE)
}
if {$argc >= 1} {
    set directive [lindex $argv 0]
}
set max_threads 4
if {[info exists ::env(FFFF_VIVADO_MAX_THREADS)]} {
    set max_threads $::env(FFFF_VIVADO_MAX_THREADS)
}
set_param general.maxThreads $max_threads

file mkdir $out_dir

read_verilog $soc_rtl
read_verilog -sv \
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
    [file join $repo_root rtl soc minisys_soc_top.sv]

read_xdc -mode out_of_context $xdc_file

if {$directive eq "Default"} {
    synth_design -top minisys_soc_top -part $part_name -mode out_of_context
} else {
    synth_design -top minisys_soc_top -part $part_name -mode out_of_context -directive $directive
}

report_utilization -file [file join $out_dir utilization.rpt]
report_utilization -hierarchical -hierarchical_depth 3 -file [file join $out_dir utilization_hier.rpt]
report_timing_summary -delay_type max -max_paths 10 -file [file join $out_dir timing_summary.rpt]

set fp [open [file join $out_dir summary.txt] w]
set dsps   [get_cells -quiet -hierarchical -filter {PRIMITIVE_TYPE =~ MULT.dsp.*}]
set ramb36 [get_cells -quiet -hierarchical -filter {PRIMITIVE_TYPE =~ BMEM.bram.RAMB36*}]
set ramb18 [get_cells -quiet -hierarchical -filter {PRIMITIVE_TYPE =~ BMEM.bram.RAMB18*}]
puts $fp "TOP=minisys_soc_top"
puts $fp "VARIANT=$variant"
puts $fp "DIRECTIVE=$directive"
puts $fp "DSP48E1_TOTAL=[llength $dsps]"
puts $fp "RAMB36_TOTAL=[llength $ramb36]"
puts $fp "RAMB18_TOTAL=[llength $ramb18]"
foreach c $ramb36 { puts $fp "RAMB36: $c" }
foreach c $ramb18 { puts $fp "RAMB18: $c" }
close $fp

puts "INFO: H0-2 MinisysSoC OOC synthesis ($variant) completed -> $out_dir"
exit 0

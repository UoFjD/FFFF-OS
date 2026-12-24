# Parameterized OOC Vivado 2026.2 synthesis for H0-1b sweeps & L2 evaluation
# Usage: vivado -mode batch -source ooc_sweep.tcl -tclargs <rtl_file> <top_name> <out_dir> [directive]

set_param general.maxThreads 4

if {$argc < 3} {
    puts "ERROR: usage: ooc_sweep.tcl <rtl_file> <top_name> <out_dir> [directive]"
    exit 1
}

set rtl_file  [file normalize [lindex $argv 0]]
set top_name  [lindex $argv 1]
set out_dir   [file normalize [lindex $argv 2]]
set directive [expr {$argc >= 4 ? [lindex $argv 3] : "Default"}]

set script_dir [file dirname [file normalize [info script]]]
set repo_root  [file normalize [file join $script_dir .. ..]]
set ram_file   [file join $repo_root rtl naxriscv src main verilog ffff_sdp_ram_be.sv]
set xdc_file   [file join $script_dir ooc_naxriscv.xdc]
set part_name  "xc7a100tfgg484-1"

file mkdir $out_dir

read_verilog $rtl_file
if {[file exists $ram_file]} {
    read_verilog -sv $ram_file
}
read_xdc -mode out_of_context $xdc_file

if {$directive eq "PerformanceOptimized"} {
    synth_design -top $top_name -part $part_name -mode out_of_context -directive PerformanceOptimized -retiming
} else {
    synth_design -top $top_name -part $part_name -mode out_of_context
}

report_utilization -file [file join $out_dir utilization.rpt]
report_utilization -hierarchical -hierarchical_depth 3 -file [file join $out_dir utilization_hier.rpt]
report_timing_summary -delay_type max -max_paths 10 -file [file join $out_dir timing_summary.rpt]

set fp [open [file join $out_dir summary.txt] w]
set dsps   [get_cells -quiet -hierarchical -filter {PRIMITIVE_TYPE =~ MULT.dsp.*}]
set ramb36 [get_cells -quiet -hierarchical -filter {PRIMITIVE_TYPE =~ BMEM.bram.RAMB36*}]
set ramb18 [get_cells -quiet -hierarchical -filter {PRIMITIVE_TYPE =~ BMEM.bram.RAMB18*}]
puts $fp "TOP=$top_name"
puts $fp "DIRECTIVE=$directive"
puts $fp "DSP48E1_TOTAL=[llength $dsps]"
puts $fp "RAMB36_TOTAL=[llength $ramb36]"
puts $fp "RAMB18_TOTAL=[llength $ramb18]"
foreach c $ramb36 { puts $fp "RAMB36: $c" }
foreach c $ramb18 { puts $fp "RAMB18: $c" }
close $fp

puts "INFO: ooc_sweep ($top_name, $directive) done -> $out_dir"
exit 0

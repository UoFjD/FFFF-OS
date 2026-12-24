# Out-of-Context (OOC) Vivado 2026.2 synthesis for single-core NaxRiscv
# Target: xc7a100tfgg484-1 (Minisys IV3.2)
# Variant selection: optional FFFF_VIVADO_VARIANT (baseline|aotlookup).

set script_dir [file dirname [file normalize [info script]]]
set repo_root  [file normalize [file join $script_dir .. ..]]

set variant "baseline"
if {[info exists ::env(FFFF_VIVADO_VARIANT)] && $::env(FFFF_VIVADO_VARIANT) ne ""} {
    set variant $::env(FFFF_VIVADO_VARIANT)
}
if {$variant eq "baseline"} {
    set profile  "minisys_v1"
    set out_name "h0-ooc"
} elseif {$variant eq "aotlookup"} {
    set profile  "minisys_aotlookup"
    set out_name "h0-ooc-aotlookup"
} else {
    error "Unknown Variant '$variant' (expected baseline or aotlookup)"
}

source [file join $repo_root build gen $profile vivado_vars.tcl]
if {$FFFF_VARIANT ne $variant} {
    error "vivado_vars.tcl variant '$FFFF_VARIANT' does not match requested '$variant'"
}
set rtl_file   [file join $repo_root $FFFF_RTL_DIR NaxRiscv.v]
set ram_file   [file join $repo_root rtl naxriscv src main verilog ffff_sdp_ram_be.sv]
set xdc_file   [file join $script_dir ooc_naxriscv.xdc]
set out_dir    [file join $repo_root build vivado $out_name]
set part_name  $FFFF_PART
set max_threads 4
if {[info exists ::env(FFFF_VIVADO_MAX_THREADS)]} {
    set max_threads $::env(FFFF_VIVADO_MAX_THREADS)
}
set_param general.maxThreads $max_threads

file mkdir $out_dir

set avail [get_parts -quiet $part_name]
if {$avail eq ""} {
    puts "ERROR: part $part_name not found in Vivado installation"
    exit 1
}
puts "INFO: verified part $avail"

if {![file exists $rtl_file]} {
    puts "ERROR: RTL file not found: $rtl_file"
    exit 1
}

read_verilog $rtl_file
if {[file exists $ram_file]} {
    read_verilog -sv $ram_file
}

# Load OOC clock + HD.CLK_SRC constraints BEFORE synth_design for timing-driven synthesis
read_xdc -mode out_of_context $xdc_file

set directive "Default"
if {$variant eq "aotlookup"} {
    set directive "PerformanceOptimized"
}
if {[info exists ::env(FFFF_SYNTH_DIRECTIVE)] && $::env(FFFF_SYNTH_DIRECTIVE) ne ""} {
    set directive $::env(FFFF_SYNTH_DIRECTIVE)
}

if {$directive eq "Default"} {
    synth_design -top NaxRiscv -part $part_name -mode out_of_context
} else {
    synth_design -top NaxRiscv -part $part_name -mode out_of_context -directive $directive
}

report_utilization -file [file join $out_dir utilization.rpt]
report_utilization -hierarchical -hierarchical_depth 3 -file [file join $out_dir utilization_hier.rpt]
report_timing_summary -delay_type max -max_paths 10 -file [file join $out_dir timing_summary.rpt]

# Inspect DSP48E1 and BRAM primitive distribution + top-level port count
set fp [open [file join $out_dir primitives_summary.txt] w]
set top_ports [get_ports]
puts $fp "TOP_PORTS_TOTAL=[llength $top_ports]"
set dsps [get_cells -quiet -hierarchical -filter {PRIMITIVE_TYPE =~ MULT.dsp.*}]
puts $fp "DSP48E1_TOTAL=[llength $dsps]"
foreach c $dsps {
    puts $fp "DSP: $c"
}
set ramb36 [get_cells -quiet -hierarchical -filter {PRIMITIVE_TYPE =~ BMEM.bram.RAMB36*}]
set ramb18 [get_cells -quiet -hierarchical -filter {PRIMITIVE_TYPE =~ BMEM.bram.RAMB18*}]
puts $fp "RAMB36_TOTAL=[llength $ramb36]"
puts $fp "RAMB18_TOTAL=[llength $ramb18]"
foreach c $ramb36 {
    puts $fp "RAMB36: $c"
}
foreach c $ramb18 {
    puts $fp "RAMB18: $c"
}
close $fp

puts "INFO: H0-1 OOC synthesis ($variant) completed successfully -> $out_dir"
exit 0

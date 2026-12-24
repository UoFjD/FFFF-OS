set_param general.maxThreads 4
set dir [file dirname [file normalize [info script]]]
create_project -force ddr9091 ./proj -part xc7a100tfgg484-1
source [file join $dir clocks_ddr9091.tcl]
create_ddr9091_clocks clk_wiz_probe
create_ip -name mig_7series -vendor xilinx.com -library ip -version 4.2 -module_name mig_ddr3_1v5
set_property CONFIG.XML_INPUT_FILE [file join $dir mig_ddr9091.prj] [get_ips mig_ddr3_1v5]
generate_target all [get_ips]
# Project mode builds OOC IPs as dependencies of synth_1.
add_files -norecurse [file join $dir ../../rtl/board/ddr9091_probe.sv]
add_files -fileset constrs_1 -norecurse [file join $dir ddr9091_probe.xdc]
set_property top ddr9091_probe [current_fileset]
launch_runs synth_1 -jobs 4
wait_on_run synth_1
if {[get_property PROGRESS [get_runs synth_1]] ne "100%"} {error "synth failed"}
launch_runs impl_1 -to_step write_bitstream -jobs 4
wait_on_run impl_1
if {[get_property PROGRESS [get_runs impl_1]] ne "100%"} {error "impl failed"}
open_run impl_1
report_timing_summary -delay_type min_max -file timing.rpt
report_drc -file drc.rpt
report_route_status -file route.rpt
if {![regexp {All user specified timing constraints are met} [report_timing_summary -return_string]]} {error "Timing failed"}
file copy -force proj/ddr9091.runs/impl_1/ddr9091_probe.bit ddr9091_probe.bit
exit

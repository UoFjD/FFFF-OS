set_param general.maxThreads 4
set script_dir [file dirname [file normalize [info script]]]
set repo_root  [file normalize [file join $script_dir .. ..]]
set out_dir    [file join $repo_root build vivado flash-writer]
file mkdir $out_dir
create_project -force flash_writer [file join $out_dir proj] -part xc7a100tfgg484-1
add_files -norecurse [file join $repo_root rtl board flash_writer_probe.sv]
add_files -fileset constrs_1 -norecurse [file join $script_dir flash_writer_probe.xdc]
set_property top flash_writer_probe [current_fileset]
launch_runs synth_1 -jobs 4
wait_on_run synth_1
if {[get_property PROGRESS [get_runs synth_1]] ne "100%"} { error "synth_1 failed" }
launch_runs impl_1 -to_step write_bitstream -jobs 4
wait_on_run impl_1
if {[get_property PROGRESS [get_runs impl_1]] ne "100%"} { error "impl_1 failed" }
open_run impl_1
report_utilization -file [file join $out_dir utilization.rpt]
report_timing_summary -delay_type min_max -max_paths 5 -file [file join $out_dir timing_summary.rpt]
file copy -force [file join $out_dir proj flash_writer.runs impl_1 flash_writer_probe.bit] [file join $out_dir flash_writer_probe.bit]
exit 0

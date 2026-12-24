set root [file normalize [file join [file dirname [info script]] ../..]]
read_verilog -sv $root/rtl/board/rmii_scan.sv
read_xdc $root/tools/vivado/rmii_scan.xdc
synth_design -top rmii_scan -part xc7a100tfgg484-1
opt_design
place_design
route_design
report_timing_summary -file timing.rpt
report_io -file io.rpt
write_bitstream -force rmii_scan.bit

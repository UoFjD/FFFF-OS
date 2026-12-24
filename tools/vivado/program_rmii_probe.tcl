# Volatile programming only, restricted to the lab Minisys JTAG target.
if {$argc != 1 || ![file isfile [lindex $argv 0]]} {error "Expected one probe bitstream"}
open_hw_manager
connect_hw_server -url localhost:3121
set target [get_hw_targets localhost:3121/xilinx_tcf/Xilinx/1234-tulA]
if {[llength $target] != 1} {error "Minisys cable not unique"}
current_hw_target $target
open_hw_target $target
set dev [get_hw_devices -of_objects $target]
if {[llength $dev] != 1 || [get_property PART $dev] ne "xc7a100t" ||
    [get_property IDCODE_HEX $dev] ne "13631093"} {error "Unexpected Minisys JTAG chain"}
puts "Minisys $dev [get_property IDCODE_HEX $dev]"
current_hw_device $dev
set_property PROGRAM.FILE [file normalize [lindex $argv 0]] $dev
program_hw_devices $dev
close_hw_target
disconnect_hw_server
close_hw_manager

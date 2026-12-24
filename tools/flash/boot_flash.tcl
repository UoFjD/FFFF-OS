# Reboot the Minisys FPGA from the programmed SPI flash image.
set repo_root [file normalize [file join [file dirname [file normalize [info script]]] .. ..]]
set ltx [file normalize [file join $repo_root assets board minisys_board_top.ltx]]
open_hw_manager
connect_hw_server -url localhost:3121
set target [get_hw_targets localhost:3121/xilinx_tcf/Xilinx/1234-tulA]
if {[llength $target] != 1} { error "Minisys cable not unique" }
current_hw_target $target
open_hw_target $target
set dev [get_hw_devices -of_objects $target]
if {[llength $dev] != 1 || [get_property PART $dev] ne "xc7a100t" ||
    [get_property IDCODE_HEX $dev] ne "13631093"} { error "Unexpected Minisys JTAG chain" }
puts "Minisys $dev [get_property IDCODE_HEX $dev]"
current_hw_device $dev
if {[catch {boot_hw_device -timeout 15 $dev} msg]} {
    puts "BOOT_RESULT_ERROR: $msg"
    catch {boot_hw_device -disable_done_check -timeout 5 $dev}
} else {
    puts "BOOT_RESULT_OK"
}
close_hw_target
disconnect_hw_server
close_hw_manager
exit

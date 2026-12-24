# From the matching board build directory, after programming the matching bitstream:
#   -tclargs status                 inspect boot/DDR/PHY flags only
#   -tclargs image.bin 0 manual     SW0=1 at reset, SW2=0 until verified
#   -tclargs image.bin 0 run        assert VIO reset, load, verify, release
# Offset is relative to DDR base 0x80000000, in bytes. No Flash writes.
proc vio_status {} {
    global vio status_probe
    refresh_hw_vio $vio
    set raw [get_property INPUT_VALUE $status_probe]
    if {[scan $raw %x value] != 1} {error "Invalid VIO status '$raw'"}
    return $value
}
proc vio_control {value} {
    global control_probe
    set_property OUTPUT_VALUE [format %x $value] $control_probe
    commit_hw_vio $control_probe
}
proc report_board {} {
    set s [vio_status]
    puts [format {LED=%06X PHY_RESET_OK=%d PHY_ID=%d INIT_DONE=%d JTAG_MODE=%d JTAG_OWN=%d RESET=%d MIG_LOCK=%d CAL=%d} \
        [expr {$s >> 8}] {*}[lmap i {7 6 5 4 3 2 1 0} {expr {($s >> $i) & 1}}]]
}
proc axi_read {axi addr beats} {
    create_hw_axi_txn rd_txn $axi -type read -address $addr -len $beats -force
    run_hw_axi [get_hw_axi_txns rd_txn]
    return [string tolower [string map {_ {} { } {}} [get_property DATA [get_hw_axi_txns rd_txn]]]]
}
proc load_image {axi raw base} {
    # Vivado DATA is displayed most significant beat first. Build each burst
    # from little-endian 64-bit words. INCR bursts may not cross a 4 KiB page.
    set n [string length $raw]
    append raw [string repeat "\x00" [expr {(-$n) & 7}]]
    set size [string length $raw]
    for {set pos 0} {$pos < $size} {incr pos $bytes} {
        set off [expr {$base+$pos}]
        set addr [format %08x $off]
        set bytes [expr {min(2048,4096-($off & 4095),$size-$pos)}]
        set beats [expr {$bytes/8}]
        binary scan $raw @${pos}a${bytes} block
        binary scan $block w* words
        set hex [join [lmap w [lreverse $words] {format %016llx [expr {$w & 0xffffffffffffffff}]}] ""]
        create_hw_axi_txn wr_txn $axi -type write -address $addr -len $beats -data $hex -force
        run_hw_axi [get_hw_axi_txns wr_txn]
        if {[axi_read $axi $addr $beats] ne $hex} {error "DDR readback mismatch at 0x$addr"}
        if {$pos == 0 && [axi_read $axi $addr 1] ne [string range $hex end-15 end]} {
            error "Unexpected AXI burst byte order at 0x$addr"
        }
    }
    puts "PASS DDR write and readback: $n bytes at offset [format 0x%08X $base]"
}
if {$argc < 1 || $argc > 5} {error "Expected status or image.bin ?offset? ?manual|run? ?extra.bin extra_offset?"}
lassign $argv image offset mode extra_image extra_offset
if {$mode eq ""} {set mode manual}
if {$offset eq ""} {set offset 0}
if {$mode ni {manual run}} {error "Invalid boot mode"}
if {$image ne "status"} {
    set n [file size $image]
    if {![string is integer -strict $offset] || $offset < 0 || ($offset & 7) ||
        $n == 0 || $offset + $n > 0x20000000 || ($mode eq "run" && $offset != 0)} {
        error "Invalid image size or DDR offset"
    }
    set fp [open $image rb]
    set raw [read $fp]
    close $fp
}
if {$extra_image ne ""} {
    if {![file isfile $extra_image] || ![string is integer -strict $extra_offset] ||
        $extra_offset < 0 || ($extra_offset & 7)} {
        error "Invalid extra image or DDR offset"
    }
    set en [file size $extra_image]
    if {$en == 0 || $extra_offset + $en > 0x20000000} {
        error "Invalid extra image size or DDR offset"
    }
    set efp [open $extra_image rb]
    set eraw [read $efp]
    close $efp
}
if {[info exists ::env(FFFF_BOARD_LTX)] && $::env(FFFF_BOARD_LTX) ne ""} {
    set probes [file normalize $::env(FFFF_BOARD_LTX)]
} else {
    set ltx_stem "minisys_board_top"
    if {[info exists ::env(FFFF_VIVADO_VARIANT)] && $::env(FFFF_VIVADO_VARIANT) eq "aotlookup"} {
        set ltx_stem "minisys_board_top_aotlookup"
    }
    set probes [file normalize ${ltx_stem}.ltx]
}
if {![file isfile $probes]} {error "Run from the matching board build directory with matching .ltx ($probes)"}
open_hw_manager
connect_hw_server -url localhost:3121
set target [get_hw_targets localhost:3121/xilinx_tcf/Xilinx/1234-tulA]
if {[llength $target] != 1} {error "Minisys cable not unique"}
current_hw_target $target
open_hw_target $target
set dev [get_hw_devices -of_objects $target]
if {[llength $dev] != 1 || [get_property PART $dev] ne "xc7a100t" ||
    [get_property IDCODE_HEX $dev] ne "13631093"} {error "Unexpected JTAG chain"}
current_hw_device $dev
set_property PROBES.FILE $probes $dev
refresh_hw_device $dev
set axi [get_hw_axis -of_objects $dev]
set vio [get_hw_vios -of_objects $dev]
if {[llength $axi]!=1 || [llength $vio]!=1} {error "Expected one AXI and one boot VIO"}
set control_probe [get_hw_probes -of_objects $vio -filter {NAME =~ *debug_control*}]
set status_probe [get_hw_probes -of_objects $vio -filter {NAME =~ *status_sync*}]
if {[llength $control_probe]!=1 || [llength $status_probe]!=1} {
    error "Check matching probes: [get_hw_probes -of_objects $vio]"
}
report_board
if {$image ne "status"} {
    if {$mode eq "run"} {
        vio_control 5
        after 50
        vio_control 1
        after 800
    }
    report_board
    if {([vio_status] & 0x3f) != 0x3b} {error "Require calibrated DDR, JTAG ownership and SW2 low"}
    load_image $axi $raw $offset
    if {[info exists eraw]} {
        load_image $axi $eraw $extra_offset
    }
    if {$mode eq "run"} {
        vio_control 3
        after 100
        report_board
        if {([vio_status] & 0x3f) != 0x33} {error "JTAG handoff failed"}
    } else {puts "Verified. Set SW2 high when ready to run."}
}
close_hw_target
disconnect_hw_server
close_hw_manager

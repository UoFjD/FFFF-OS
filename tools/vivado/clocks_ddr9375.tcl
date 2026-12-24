# Y18 -> MMCM 1 GHz. 200 MHz common system and reference, 100 MHz debug, 50 MHz RMII.
proc create_ddr9375_clocks {name} {
    create_ip -name clk_wiz -vendor xilinx.com -library ip -version 6.0 -module_name $name
    set_property -dict [list CONFIG.PRIM_IN_FREQ {100.000} \
        CONFIG.CLKOUT1_USED {true} CONFIG.CLKOUT1_REQUESTED_OUT_FREQ {200.000} \
        CONFIG.CLKOUT3_USED {true} CONFIG.CLKOUT3_REQUESTED_OUT_FREQ {50.000} \
        CONFIG.CLKOUT4_USED {true} CONFIG.CLKOUT4_REQUESTED_OUT_FREQ {50.000} CONFIG.CLKOUT4_REQUESTED_PHASE {225.000} \
        CONFIG.CLKOUT2_USED {true} CONFIG.CLKOUT2_REQUESTED_OUT_FREQ {100.000} \
        CONFIG.USE_LOCKED {true} CONFIG.USE_RESET {true}] [get_ips $name]
}

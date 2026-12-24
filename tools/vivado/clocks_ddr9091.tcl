# Y18 (100 MHz) -> MMCM VCO 800 MHz. CLKOUT0 = 800/4.125 = 193.939 MHz
# MIG system input (PLL x15/2 -> VCO 1454.545 MHz, /16 -> 90.909 MHz UI);
# 200 MHz ref clock is separate for IDELAYCTRL.
# CLKOUT1 = 100 MHz debug, CLKOUT2/3 = 50 MHz RMII (truncated to 50 MHz),
# CLKOUT4 = 200 MHz MIG IDELAYCTRL reference clock.
proc create_ddr9091_clocks {name} {
    create_ip -name clk_wiz -vendor xilinx.com -library ip -version 6.0 -module_name $name
    set_property -dict [list CONFIG.PRIM_IN_FREQ {100.000} \
        CONFIG.CLKOUT1_USED {true} CONFIG.CLKOUT1_REQUESTED_OUT_FREQ {193.939} \
        CONFIG.CLKOUT2_USED {true} CONFIG.CLKOUT2_REQUESTED_OUT_FREQ {100.000} \
        CONFIG.CLKOUT3_USED {true} CONFIG.CLKOUT3_REQUESTED_OUT_FREQ {50.000} \
        CONFIG.CLKOUT4_USED {true} CONFIG.CLKOUT4_REQUESTED_OUT_FREQ {50.000} CONFIG.CLKOUT4_REQUESTED_PHASE {225.000} \
        CONFIG.CLKOUT5_USED {true} CONFIG.CLKOUT5_REQUESTED_OUT_FREQ {200.000} \
        CONFIG.USE_LOCKED {true} CONFIG.USE_RESET {true}] [get_ips $name]
}

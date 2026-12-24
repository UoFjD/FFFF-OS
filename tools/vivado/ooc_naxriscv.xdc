# Out-of-Context (OOC) timing constraints for single-core NaxRiscv on xc7a100tfgg484-1
# 100 MHz (10.0 ns) constraint measures Fmax headroom over the 75 MHz Minisys target.
create_clock -name clk -period 10.000 [get_ports clk]
set_property HD.CLK_SRC BUFGCTRL_X0Y0 [get_ports clk]

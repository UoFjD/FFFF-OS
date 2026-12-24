# Out-of-Context (OOC) dual-clock timing constraints for full H0-2 MinisysSoC on xc7a100tfgg484-1
create_clock -name clk     -period 11.000 [get_ports clk]
create_clock -name eth_clk -period 20.000 [get_ports eth_clk]

set_property HD.CLK_SRC BUFGCTRL_X0Y0 [get_ports clk]
set_property HD.CLK_SRC BUFGCTRL_X0Y1 [get_ports eth_clk]

# Explicit asynchronous clock domains bridged by ASYNC_REG Gray/handshake CDCs
set_clock_groups -asynchronous -group [get_clocks clk] -group [get_clocks eth_clk]

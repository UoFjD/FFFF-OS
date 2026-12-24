# FFFF-OS EDK-A7-Minisys-IV3.2-100T Full-SoC Board XDC (xc7a100tfgg484-1)
# DDR3 pins are emitted automatically by mig_ddr3_1v5 IP from mig_ddr9091.prj.

# System clock: Y18 (Bank 14 MRCC, 100 MHz single-ended LVCMOS33)
set_property -dict {PACKAGE_PIN Y18 IOSTANDARD LVCMOS33} [get_ports sys_clk_100m]
# clk_wiz_minisys supplies the 10 ns primary clock constraint.

# Reset button P20
set_property -dict {PACKAGE_PIN P20 IOSTANDARD LVCMOS33} [get_ports btn_p20]

# UART (Bank 14, 115200 8N1)
set_property -dict {PACKAGE_PIN Y19 IOSTANDARD LVCMOS33} [get_ports uart_rxd]
set_property -dict {PACKAGE_PIN V18 IOSTANDARD LVCMOS33} [get_ports uart_txd]

# QSPI Flash (Bank 14 fixed Artix-7 config pins; CCLK via STARTUPE2)
set_property -dict {PACKAGE_PIN T19 IOSTANDARD LVCMOS33} [get_ports qspi_cs_n]
set_property -dict {PACKAGE_PIN P22 IOSTANDARD LVCMOS33} [get_ports qspi_mosi]
set_property -dict {PACKAGE_PIN R22 IOSTANDARD LVCMOS33} [get_ports qspi_miso]
set_property -dict {PACKAGE_PIN P21 IOSTANDARD LVCMOS33} [get_ports qspi_wp_n]
set_property -dict {PACKAGE_PIN R21 IOSTANDARD LVCMOS33} [get_ports qspi_hold_n]

# Verified IV3.2 RMII pinout. Forwarded rising edge = falling edge of eth_clk.
set_property -dict {PACKAGE_PIN D14 IOSTANDARD LVCMOS33 SLEW FAST} [get_ports eth_refclk]
set_property -dict {PACKAGE_PIN C13 IOSTANDARD LVCMOS33} [get_ports eth_crs_dv]
set_property -dict {PACKAGE_PIN E14 IOSTANDARD LVCMOS33} [get_ports eth_rx_er]
set_property -dict {PACKAGE_PIN E16 IOSTANDARD LVCMOS33} [get_ports {eth_rxd[0]}]
set_property -dict {PACKAGE_PIN D16 IOSTANDARD LVCMOS33} [get_ports {eth_rxd[1]}]
set_property -dict {PACKAGE_PIN C22 IOSTANDARD LVCMOS33 SLEW FAST} [get_ports eth_tx_en]
set_property -dict {PACKAGE_PIN B22 IOSTANDARD LVCMOS33 SLEW FAST} [get_ports {eth_txd[0]}]
set_property -dict {PACKAGE_PIN B21 IOSTANDARD LVCMOS33 SLEW FAST} [get_ports {eth_txd[1]}]
set_property -dict {PACKAGE_PIN A15 IOSTANDARD LVCMOS33} [get_ports eth_mdc]
set_property -dict {PACKAGE_PIN A16 IOSTANDARD LVCMOS33 PULLTYPE PULLUP} [get_ports eth_mdio]

create_generated_clock -name rmii_ref -source [get_pins refout/C] -divide_by 1 -invert [get_ports eth_refclk]
# REF rises at 10 ns. The 12.5 ns input edge captures the PREVIOUS
# symbol. Setup is at 32.5 ns, hold at 12.5 ns relative to the 10 ns launch.
set_multicycle_path 2 -setup -end -from [get_ports {eth_rxd[*] eth_crs_dv eth_rx_er}] -to [get_cells {rx_sample_reg[*]}]
# LAN8720A table 5-10: RX 3..14 ns, TX setup 4 / hold 1.5 ns.
# Allow 0..1 ns aggregate PCB flight time for RX and +/-0.5 ns skew for TX.
set_input_delay -clock rmii_ref -min 3.0 [get_ports {eth_rxd[*] eth_crs_dv eth_rx_er}]
set_input_delay -clock rmii_ref -max 15.0 [get_ports {eth_rxd[*] eth_crs_dv eth_rx_er}]
set_output_delay -clock rmii_ref -min -2.0 [get_ports {eth_txd[*] eth_tx_en}]
set_output_delay -clock rmii_ref -max 4.5 [get_ports {eth_txd[*] eth_tx_en}]

# 24 LEDs (RLD[23:16], YLD[15:8], GLD[7:0])
set_property -dict {PACKAGE_PIN K17 IOSTANDARD LVCMOS33} [get_ports {led[23]}]
set_property -dict {PACKAGE_PIN L13 IOSTANDARD LVCMOS33} [get_ports {led[22]}]
set_property -dict {PACKAGE_PIN M13 IOSTANDARD LVCMOS33} [get_ports {led[21]}]
set_property -dict {PACKAGE_PIN K14 IOSTANDARD LVCMOS33} [get_ports {led[20]}]
set_property -dict {PACKAGE_PIN K13 IOSTANDARD LVCMOS33} [get_ports {led[19]}]
set_property -dict {PACKAGE_PIN M20 IOSTANDARD LVCMOS33} [get_ports {led[18]}]
set_property -dict {PACKAGE_PIN N20 IOSTANDARD LVCMOS33} [get_ports {led[17]}]
set_property -dict {PACKAGE_PIN N19 IOSTANDARD LVCMOS33} [get_ports {led[16]}]
set_property -dict {PACKAGE_PIN M17 IOSTANDARD LVCMOS33} [get_ports {led[15]}]
set_property -dict {PACKAGE_PIN M16 IOSTANDARD LVCMOS33} [get_ports {led[14]}]
set_property -dict {PACKAGE_PIN M15 IOSTANDARD LVCMOS33} [get_ports {led[13]}]
set_property -dict {PACKAGE_PIN K16 IOSTANDARD LVCMOS33} [get_ports {led[12]}]
set_property -dict {PACKAGE_PIN L16 IOSTANDARD LVCMOS33} [get_ports {led[11]}]
set_property -dict {PACKAGE_PIN L15 IOSTANDARD LVCMOS33} [get_ports {led[10]}]
set_property -dict {PACKAGE_PIN L14 IOSTANDARD LVCMOS33} [get_ports {led[9]}]
set_property -dict {PACKAGE_PIN J17 IOSTANDARD LVCMOS33} [get_ports {led[8]}]
set_property -dict {PACKAGE_PIN F21 IOSTANDARD LVCMOS33} [get_ports {led[7]}]
set_property -dict {PACKAGE_PIN G22 IOSTANDARD LVCMOS33} [get_ports {led[6]}]
set_property -dict {PACKAGE_PIN G21 IOSTANDARD LVCMOS33} [get_ports {led[5]}]
set_property -dict {PACKAGE_PIN D21 IOSTANDARD LVCMOS33} [get_ports {led[4]}]
set_property -dict {PACKAGE_PIN E21 IOSTANDARD LVCMOS33} [get_ports {led[3]}]
set_property -dict {PACKAGE_PIN D22 IOSTANDARD LVCMOS33} [get_ports {led[2]}]
set_property -dict {PACKAGE_PIN E22 IOSTANDARD LVCMOS33} [get_ports {led[1]}]
set_property -dict {PACKAGE_PIN A21 IOSTANDARD LVCMOS33} [get_ports {led[0]}]

# 24 DIP Switches (all on Bank 34, sharing VCCO with DDR3 DQ/DQS -> SSTL15)
# sw[0]=jtag_override, sw[2]=jtag_cpu_go
set_property -dict {PACKAGE_PIN Y9  IOSTANDARD SSTL15} [get_ports {sw[23]}]
set_property -dict {PACKAGE_PIN W9  IOSTANDARD SSTL15} [get_ports {sw[22]}]
set_property -dict {PACKAGE_PIN Y7  IOSTANDARD SSTL15} [get_ports {sw[21]}]
set_property -dict {PACKAGE_PIN Y8  IOSTANDARD SSTL15} [get_ports {sw[20]}]
set_property -dict {PACKAGE_PIN AB8 IOSTANDARD SSTL15} [get_ports {sw[19]}]
set_property -dict {PACKAGE_PIN AA8 IOSTANDARD SSTL15} [get_ports {sw[18]}]
set_property -dict {PACKAGE_PIN V8  IOSTANDARD SSTL15} [get_ports {sw[17]}]
set_property -dict {PACKAGE_PIN V9  IOSTANDARD SSTL15} [get_ports {sw[16]}]
set_property -dict {PACKAGE_PIN AB6 IOSTANDARD SSTL15} [get_ports {sw[15]}]
set_property -dict {PACKAGE_PIN AB7 IOSTANDARD SSTL15} [get_ports {sw[14]}]
set_property -dict {PACKAGE_PIN V7  IOSTANDARD SSTL15} [get_ports {sw[13]}]
set_property -dict {PACKAGE_PIN AA6 IOSTANDARD SSTL15} [get_ports {sw[12]}]
set_property -dict {PACKAGE_PIN Y6  IOSTANDARD SSTL15} [get_ports {sw[11]}]
set_property -dict {PACKAGE_PIN T6  IOSTANDARD SSTL15} [get_ports {sw[10]}]
set_property -dict {PACKAGE_PIN R6  IOSTANDARD SSTL15} [get_ports {sw[9]}]
set_property -dict {PACKAGE_PIN V5  IOSTANDARD SSTL15} [get_ports {sw[8]}]
set_property -dict {PACKAGE_PIN U6  IOSTANDARD SSTL15} [get_ports {sw[7]}]
set_property -dict {PACKAGE_PIN W5  IOSTANDARD SSTL15} [get_ports {sw[6]}]
set_property -dict {PACKAGE_PIN W6  IOSTANDARD SSTL15} [get_ports {sw[5]}]
set_property -dict {PACKAGE_PIN U5  IOSTANDARD SSTL15} [get_ports {sw[4]}]
set_property -dict {PACKAGE_PIN T5  IOSTANDARD SSTL15} [get_ports {sw[3]}]
set_property -dict {PACKAGE_PIN T4  IOSTANDARD SSTL15} [get_ports {sw[2]}]
set_property -dict {PACKAGE_PIN R4  IOSTANDARD SSTL15} [get_ports {sw[1]}]
set_property -dict {PACKAGE_PIN W4  IOSTANDARD SSTL15} [get_ports {sw[0]}]

# Only synchronize the external controls and status crossings. MDIO runs
# at 227.273 kHz with a half-cycle of 2.200 us between drive and sampling.
set_false_path -to [get_cells -hier -filter {IS_SEQUENTIAL && NAME =~ ctrl_meta_reg*}]
set_false_path -from [get_ports {sw[*] btn_p20 uart_rxd qspi_miso eth_mdio}]
set_false_path -to [get_ports {led[*] uart_txd eth_mdc eth_mdio qspi_cs_n qspi_mosi qspi_wp_n qspi_hold_n}]

set_property CFGBVS VCCO [current_design]
set_property CONFIG_VOLTAGE 3.3 [current_design]
set_property BITSTREAM.GENERAL.COMPRESS TRUE [current_design]
set_property BITSTREAM.CONFIG.SPI_BUSWIDTH 4 [current_design]

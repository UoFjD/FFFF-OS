# FFFF-OS EDK-A7-Minisys-IV3.2-100T Hardware Probe v3 XDC (xc7a100tfgg484-1)
# Baseline pins from the Minisys board reference pinout:
#   - 1.5 V SSTL15 MIG DDR3-800 (ui_clk=100 MHz) + Bank 34 switches (SSTL15)
#   - SMSC LAN8720A RMII Ethernet PHY (Bank 16, 11 pins LVCMOS33, 50 MHz REFCLK on D14)
#   - QSPI Flash 32 MiB Micron (Bank 14) + UART (Bank 14) + 24 LEDs

# System clock: Y18 (Bank 14 MRCC, 100 MHz single-ended LVCMOS33)
set_property -dict {PACKAGE_PIN Y18 IOSTANDARD LVCMOS33} [get_ports sys_clk_100m]
create_clock -name sys_clk_100m -period 10.000 [get_ports sys_clk_100m]

# Reset button P20
set_property -dict {PACKAGE_PIN P20 IOSTANDARD LVCMOS33} [get_ports btn_p20_raw]

# UART (Bank 14, 115200 8N1)
set_property -dict {PACKAGE_PIN Y19 IOSTANDARD LVCMOS33} [get_ports uart_rxd]
set_property -dict {PACKAGE_PIN V18 IOSTANDARD LVCMOS33} [get_ports uart_txd]

# QSPI Flash (Bank 14 fixed Artix-7 config pins; CCLK via STARTUPE2)
set_property -dict {PACKAGE_PIN T19 IOSTANDARD LVCMOS33} [get_ports qspi_cs_n]
set_property -dict {PACKAGE_PIN P22 IOSTANDARD LVCMOS33} [get_ports qspi_mosi]
set_property -dict {PACKAGE_PIN R22 IOSTANDARD LVCMOS33} [get_ports qspi_miso]
set_property -dict {PACKAGE_PIN P21 IOSTANDARD LVCMOS33} [get_ports qspi_wp_n]
set_property -dict {PACKAGE_PIN R21 IOSTANDARD LVCMOS33} [get_ports qspi_hold_n]

# SMSC LAN8720A RMII Ethernet PHY (Bank 16, LVCMOS33)
set_property -dict {PACKAGE_PIN D14 IOSTANDARD LVCMOS33 SLEW FAST} [get_ports eth_refclk]
set_property -dict {PACKAGE_PIN A15 IOSTANDARD LVCMOS33} [get_ports eth_mdc]
set_property -dict {PACKAGE_PIN A16 IOSTANDARD LVCMOS33 PULLUP true} [get_ports eth_mdio]
set_property -dict {PACKAGE_PIN C13 IOSTANDARD LVCMOS33} [get_ports eth_crs_dv]
set_property -dict {PACKAGE_PIN E14 IOSTANDARD LVCMOS33} [get_ports eth_rx_er]
set_property -dict {PACKAGE_PIN E16 IOSTANDARD LVCMOS33} [get_ports {eth_rxd[0]}]
set_property -dict {PACKAGE_PIN D16 IOSTANDARD LVCMOS33} [get_ports {eth_rxd[1]}]
set_property -dict {PACKAGE_PIN C22 IOSTANDARD LVCMOS33} [get_ports eth_tx_en]
set_property -dict {PACKAGE_PIN B22 IOSTANDARD LVCMOS33} [get_ports {eth_txd[0]}]
set_property -dict {PACKAGE_PIN B21 IOSTANDARD LVCMOS33} [get_ports {eth_txd[1]}]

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

# 24 DIP Switches (Bank 34, sharing 1.5 V VCCO with DDR3 DQ/DQS)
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

set_clock_groups -asynchronous \
    -group [get_clocks -include_generated_clocks sys_clk_100m] \
    -group [get_clocks -of_objects [get_pins u_mig_ddr3_1v5/u_mig_ddr3_1v5_mig/u_ddr3_infrastructure/gen_mmcm.mmcm_i/CLKFBOUT]]

set_false_path -from [get_ports {sw[*] btn_p20_raw uart_rxd qspi_miso eth_crs_dv eth_rx_er eth_rxd[*] eth_mdio}]
set_false_path -to   [get_ports {led[*] uart_txd qspi_cs_n qspi_mosi qspi_wp_n qspi_hold_n eth_mdc eth_mdio eth_tx_en eth_txd[*]}]

set_property CFGBVS VCCO [current_design]
set_property CONFIG_VOLTAGE 3.3 [current_design]
set_property BITSTREAM.GENERAL.COMPRESS TRUE [current_design]
set_property BITSTREAM.CONFIG.SPI_BUSWIDTH 4 [current_design]

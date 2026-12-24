# Payloads remain stable while a request or Gray pointer crosses two flops.
# Bound inter-domain flight to less than one period of the faster clock.
# Limit to this interface's destination pins, never the synchronizer chain.
set_max_delay -datapath_only 9.000 -from [get_clocks clk_out3_clk_wiz_minisys] -to [get_pins -hier -filter {NAME =~ */u_stat_cdc/d_data_reg*/D || NAME =~ */eth_reset_cpu_meta_reg/D || NAME =~ */u_rx_queue/rd_meta_reg*/D || NAME =~ */u_stat_cdc/req_meta_reg/D || NAME =~ */u_stat_cdc/rst_req_meta_reg/D || NAME =~ */u_cfg_cdc/ack_meta_reg/D || NAME =~ */u_cfg_cdc/rst_ack_meta_reg/D || NAME =~ */u_rx_queue/wgray_meta_reg*/D || NAME =~ */u_tx_queue/rgray_meta_reg*/D}]
set_max_delay -datapath_only 9.000 -from [get_clocks clk_pll_i] -to [get_pins -hier -filter {NAME =~ */u_cfg_cdc/d_data_reg*/D || NAME =~ */u_tx_queue/rd_meta_reg*/D || NAME =~ */u_cfg_cdc/req_meta_reg/D || NAME =~ */u_cfg_cdc/rst_req_meta_reg/D || NAME =~ */u_stat_cdc/ack_meta_reg/D || NAME =~ */u_stat_cdc/rst_ack_meta_reg/D || NAME =~ */u_tx_queue/wgray_meta_reg*/D || NAME =~ */u_rx_queue/rgray_meta_reg*/D}]
# Asynchronous assertion, synchronous local release.
set_false_path -to [get_pins -hier -filter {NAME =~ */u_eth_rst_sync/release_pipe_reg*/CLR || NAME =~ cpu_rst_pipe_reg*/PRE}]
# Bound the debug snapshot and request together at the first sampling stage.
set_max_delay -datapath_only 9.000 -from [get_clocks clk_pll_i] -to [get_pins -hier -filter {NAME =~ status_meta_reg*/D}]

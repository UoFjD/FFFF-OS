# Experimental floorplan for 90.909 MHz closure (fast9091-fp1).
# Keep Fetch/FetchCache/GShare logic compact in clock region X1Y1 (right-middle)
# and the ALU input stages in X1Y2 (right-lower-middle).
create_pblock pb_fetch
resize_pblock pb_fetch -add {SLICE_X52Y50:SLICE_X89Y99}
resize_pblock pb_fetch -add {RAMB36_X1Y10:RAMB36_X3Y19}
resize_pblock pb_fetch -add {RAMB18_X1Y20:RAMB18_X3Y39}
add_cells_to_pblock pb_fetch [get_cells -hier -filter {IS_PRIMITIVE && (NAME =~ u_soc_top/u_soc/cpu_thread_core/FetchPlugin_* || NAME =~ u_soc_top/u_soc/cpu_thread_core/FetchCachePlugin_* || NAME =~ u_soc_top/u_soc/cpu_thread_core/GSharePlugin_*)}]

create_pblock pb_alu
resize_pblock pb_alu -add {SLICE_X52Y100:SLICE_X89Y149}
add_cells_to_pblock pb_alu [get_cells -hier -filter {IS_PRIMITIVE && (NAME =~ u_soc_top/u_soc/cpu_thread_core/ALU0_* || NAME =~ u_soc_top/u_soc/cpu_thread_core/ALU1_*)}]

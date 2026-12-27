; Synthetic AMDGPU assembly fixture for scripts/tests/test_isa_mix.py
; Not a model or hardware measurement.

_kernel_alpha:                          ; @_kernel_alpha
; %bb.0:
	v_wmma_f32_16x16x16_f16 v[0:3], v[4:7], v[8:11]
	global_load_dword v0, v[2:3], off
	buffer_store_dword v0, v[2:3], off
	ds_write_b32 v0, v1
	ds_read_b32 v2, v0
	v_fma_f32 v4, v5, v6, v7
	v_pk_fma_f16 v[0:1], v[2:3], v[4:5]
	s_waitcnt vmcnt(0) lgkmcnt(0)
	s_barrier
	s_branch .LBB0_1
.Lfunc_end0:
	.size _kernel_alpha, .Lfunc_end0-_kernel_alpha

_kernel_helper:                         ; @_kernel_helper
	v_mov_b32_e32 v0, 1
	s_endpgm
.Lfunc_end1:
	.size _kernel_helper, .Lfunc_end1-_kernel_helper

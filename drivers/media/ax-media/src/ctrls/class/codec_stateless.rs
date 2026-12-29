//! 无状态编解码控件。

use super::CtrlClass;

/// `V4L2_CTRL_CLASS_CODEC_STATELESS` —— 无状态编解码控件。
pub const CLASS_ID: u32 = CtrlClass::CodecStateless as u32;

/// `V4L2_CID_CODEC_STATELESS_CLASS = (V4L2_CTRL_CLASS_CODEC_STATELESS | 1)`。
pub const CID_CLASS: u32 = CLASS_ID | 1;

/// `V4L2_CID_CODEC_STATELESS_BASE = (V4L2_CTRL_CLASS_CODEC_STATELESS | 0x900) = 0x00a40900`。
pub const CID_BASE: u32 = CLASS_ID | 0x900;

// ── 无状态编解码控制 ID ───────────────────────────────────

/// V4L2 无状态编解码类控制 ID（`V4L2_CID_CODEC_STATELESS_BASE` + 偏移）。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecStatelessClassCtrl {
    // H.264
    /// Control ID selecting slice-based or frame-based H.264 decoding.
    StatelessH264DecodeMode = CID_BASE,
    /// Control ID selecting H.264 start-code framing.
    StatelessH264StartCode = CID_BASE + 1,
    /// Control ID carrying the H.264 sequence parameter set.
    StatelessH264Sps     = CID_BASE + 2,
    /// Control ID carrying the H.264 picture parameter set.
    StatelessH264Pps     = CID_BASE + 3,
    /// Control ID carrying H.264 4x4 and 8x8 scaling matrices.
    StatelessH264ScalingMatrix = CID_BASE + 4,
    /// Control ID carrying H.264 weighted-prediction tables.
    StatelessH264PredWeights = CID_BASE + 5,
    /// Control ID carrying per-slice H.264 decoder syntax.
    StatelessH264SliceParams = CID_BASE + 6,
    /// Control ID carrying frame-invariant H.264 decoder parameters.
    StatelessH264DecodeParams = CID_BASE + 7,

    // FWHT（vicodec 驱动）
    /// Control ID carrying FWHT frame parameters.
    StatelessFwhtParams  = CID_BASE + 100,

    // VP8
    /// Control ID carrying parsed VP8 frame-header parameters.
    StatelessVp8Frame    = CID_BASE + 200,

    // MPEG-2
    /// Control ID carrying the MPEG-2 sequence header.
    StatelessMpeg2Sequence = CID_BASE + 220,
    /// Control ID carrying the MPEG-2 picture header.
    StatelessMpeg2Picture = CID_BASE + 221,
    /// Control ID carrying MPEG-2 quantization matrices.
    StatelessMpeg2Quantisation = CID_BASE + 222,

    // VP9
    /// Control ID carrying parsed VP9 frame-header parameters.
    StatelessVp9Frame    = CID_BASE + 300,
    /// Control ID carrying VP9 compressed-header probability updates.
    StatelessVp9CompressedHdr = CID_BASE + 301,

    // HEVC
    /// Control ID carrying the HEVC sequence parameter set.
    StatelessHevcSps     = CID_BASE + 400,
    /// Control ID carrying the HEVC picture parameter set.
    StatelessHevcPps     = CID_BASE + 401,
    /// Control ID carrying per-slice HEVC decoder syntax.
    StatelessHevcSliceParams = CID_BASE + 402,
    /// Control ID carrying HEVC scaling matrices.
    StatelessHevcScalingMatrix = CID_BASE + 403,
    /// Control ID carrying frame-level HEVC decoder parameters.
    StatelessHevcDecodeParams = CID_BASE + 404,
    /// Control ID selecting slice-based or frame-based HEVC decoding.
    StatelessHevcDecodeMode = CID_BASE + 405,
    /// Control ID selecting HEVC start-code framing.
    StatelessHevcStartCode = CID_BASE + 406,
    /// Control ID carrying HEVC entry-point byte offsets.
    StatelessHevcEntryPointOffsets = CID_BASE + 407,
    /// Control ID carrying HEVC extended short-term RPS data.
    StatelessHevcExtSpsStRps = CID_BASE + 408,
    /// Control ID carrying HEVC extended long-term RPS data.
    StatelessHevcExtSpsLtRps = CID_BASE + 409,

    // AV1
    /// Control ID carrying the AV1 sequence header.
    StatelessAv1Sequence = CID_BASE + 500,
    /// Control ID carrying AV1 tile-group entry locations.
    StatelessAv1TileGroupEntry = CID_BASE + 501,
    /// Control ID carrying parsed AV1 frame-header parameters.
    StatelessAv1Frame    = CID_BASE + 502,
    /// Control ID carrying AV1 film-grain synthesis parameters.
    StatelessAv1FilmGrain = CID_BASE + 505,
}

// ── H.264 ────────────────────────────────────────────────

/// `enum v4l2_stateless_h264_decode_mode` —— `V4L2_CID_STATELESS_H264_DECODE_MODE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatelessH264DecodeMode {
    /// Decodes each input buffer as one H.264 slice.
    SliceBased = 0,
    /// Decodes each input buffer as a complete H.264 frame.
    FrameBased = 1,
}

/// `enum v4l2_stateless_h264_start_code` —— `V4L2_CID_STATELESS_H264_START_CODE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatelessH264StartCode {
    /// Coded H.264 buffers contain no start codes.
    None   = 0,
    /// Coded H.264 buffers use Annex-B start codes.
    AnnexB = 1,
}

/// `V4L2_H264_SPS_CONSTRAINT_SET*_FLAG`。
pub mod h264_sps_constraint_set {
    /// H.264 SPS `constraint_set0_flag` bit.
    pub const SET0: u32 = 0x01;
    /// H.264 SPS `constraint_set1_flag` bit.
    pub const SET1: u32 = 0x02;
    /// H.264 SPS `constraint_set2_flag` bit.
    pub const SET2: u32 = 0x04;
    /// H.264 SPS `constraint_set3_flag` bit.
    pub const SET3: u32 = 0x08;
    /// H.264 SPS `constraint_set4_flag` bit.
    pub const SET4: u32 = 0x10;
    /// H.264 SPS `constraint_set5_flag` bit.
    pub const SET5: u32 = 0x20;
}

/// `V4L2_H264_SPS_FLAG_*`。
pub mod h264_sps_flag {
    /// Indicates independently coded colour planes.
    pub const SEPARATE_COLOUR_PLANE: u32 = 0x01;
    /// Enables transform bypass when QP'Y is zero.
    pub const QPPRIME_Y_ZERO_TRANSFORM_BYPASS: u32 = 0x02;
    /// Sets `delta_pic_order_always_zero_flag`.
    pub const DELTA_PIC_ORDER_ALWAYS_ZERO: u32 = 0x04;
    /// Allows gaps in `frame_num` values.
    pub const GAPS_IN_FRAME_NUM_VALUE_ALLOWED: u32 = 0x08;
    /// Indicates that all macroblocks are frame-coded.
    pub const FRAME_MBS_ONLY: u32 = 0x10;
    /// Enables macroblock-adaptive frame/field coding.
    pub const MB_ADAPTIVE_FRAME_FIELD: u32 = 0x20;
    /// Selects direct 8x8 motion-vector inference.
    pub const DIRECT_8X8_INFERENCE: u32 = 0x40;
}

/// `V4L2_H264_PPS_FLAG_*`。
pub mod h264_pps_flag {
    /// Selects CABAC instead of CAVLC entropy coding.
    pub const ENTROPY_CODING_MODE: u32 = 0x0001;
    /// Signals a bottom-field picture order value.
    pub const BOTTOM_FIELD_PIC_ORDER_IN_FRAME_PRESENT: u32 = 0x0002;
    /// Enables weighted prediction for P and SP slices.
    pub const WEIGHTED_PRED: u32 = 0x0004;
    /// Indicates slice deblocking-filter control is present.
    pub const DEBLOCKING_FILTER_CONTROL_PRESENT: u32 = 0x0008;
    /// Enables constrained intra prediction.
    pub const CONSTRAINED_INTRA_PRED: u32 = 0x0010;
    /// Indicates the redundant-picture count is present.
    pub const REDUNDANT_PIC_CNT_PRESENT: u32 = 0x0020;
    /// Enables 8x8 transform mode.
    pub const TRANSFORM_8X8_MODE: u32 = 0x0040;
    /// Indicates explicit non-flat scaling matrices are supplied.
    pub const SCALING_MATRIX_PRESENT: u32 = 0x0080;
}

/// `V4L2_H264_TOP_FIELD_REF` / `V4L2_H264_BOTTOM_FIELD_REF` / `V4L2_H264_FRAME_REF`。
pub mod h264_field_ref {
    /// References the top field of the DPB picture.
    pub const TOP: u8 = 0x1;
    /// References the bottom field of the DPB picture.
    pub const BOTTOM: u8 = 0x2;
    /// References the complete frame in the DPB.
    pub const FRAME: u8 = 0x3;
}

/// `V4L2_H264_NUM_DPB_ENTRIES` —— 最大 DPB 条目数。
pub const H264_NUM_DPB_ENTRIES: usize = 16;
/// `V4L2_H264_REF_LIST_LEN = (2 * V4L2_H264_NUM_DPB_ENTRIES)`。
pub const H264_REF_LIST_LEN: usize = 2 * H264_NUM_DPB_ENTRIES;

/// `V4L2_H264_SLICE_TYPE_*`。
pub mod h264_slice_type {
    /// Predicted slice.
    pub const P: u8 = 0;
    /// Bi-predictive slice.
    pub const B: u8 = 1;
    /// Intra-coded slice.
    pub const I: u8 = 2;
    /// Switching-predicted slice.
    pub const SP: u8 = 3;
    /// Switching-intra slice.
    pub const SI: u8 = 4;
}

/// `V4L2_H264_SLICE_FLAG_*`。
pub mod h264_slice_flag {
    /// Uses spatial direct motion-vector prediction.
    pub const DIRECT_SPATIAL_MV_PRED: u32 = 0x01;
    /// Marks an SP slice used for stream switching.
    pub const SP_FOR_SWITCH: u32 = 0x02;
}

/// `V4L2_H264_DPB_ENTRY_FLAG_*`。
pub mod h264_dpb_entry_flag {
    /// Marks the decoded-picture-buffer entry as valid.
    pub const VALID: u8 = 0x01;
    /// Marks the entry as active for the current picture.
    pub const ACTIVE: u8 = 0x02;
    /// Marks the entry as a long-term reference.
    pub const LONG_TERM: u8 = 0x04;
    /// Marks the entry as storing a field picture.
    pub const FIELD: u8 = 0x08;
}

/// `V4L2_H264_DECODE_PARAM_FLAG_*`。
pub mod h264_decode_param_flag {
    /// Marks the picture as an IDR picture.
    pub const IDR_PIC: u32 = 0x01;
    /// Marks the picture as field-coded.
    pub const FIELD_PIC: u32 = 0x02;
    /// Selects the bottom field of a field-coded picture.
    pub const BOTTOM_FIELD: u32 = 0x04;
    /// Marks the picture as a P frame.
    pub const PFRAME: u32 = 0x08;
    /// Marks the picture as a B frame.
    pub const BFRAME: u32 = 0x10;
}

/// `struct v4l2_ctrl_h264_sps` —— H.264 序列参数集。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlH264Sps {
    /// H.264 profile identifier (`profile_idc`).
    pub profile_idc: u8,
    /// Bitmask of `h264_sps_constraint_set` flags.
    pub constraint_set_flags: u8,
    /// H.264 level identifier (`level_idc`).
    pub level_idc: u8,
    /// Identifier of this sequence parameter set.
    pub seq_parameter_set_id: u8,
    /// Chroma format: 0 mono, 1 4:2:0, 2 4:2:2, or 3 4:4:4.
    pub chroma_format_idc: u8,
    /// Luma bit depth minus eight.
    pub bit_depth_luma_minus8: u8,
    /// Chroma bit depth minus eight.
    pub bit_depth_chroma_minus8: u8,
    /// Log2 maximum frame number minus four.
    pub log2_max_frame_num_minus4: u8,
    /// Picture-order-count derivation method (0, 1, or 2).
    pub pic_order_cnt_type: u8,
    /// Log2 maximum POC LSB minus four.
    pub log2_max_pic_order_cnt_lsb_minus4: u8,
    /// Maximum number of reference frames.
    pub max_num_ref_frames: u8,
    /// Reference frames in the POC cycle.
    pub num_ref_frames_in_pic_order_cnt_cycle: u8,
    /// Per-reference-frame POC offsets.
    pub offset_for_ref_frame: [i32; 255],
    /// POC offset for non-reference pictures.
    pub offset_for_non_ref_pic: i32,
    /// POC offset from top to bottom field.
    pub offset_for_top_to_bottom_field: i32,
    /// Picture width in macroblocks minus one.
    pub pic_width_in_mbs_minus1: u16,
    /// Picture height in map units minus one.
    pub pic_height_in_map_units_minus1: u16,
    /// Bitmask of `h264_sps_flag` values.
    pub flags: u32,
}

/// `struct v4l2_ctrl_h264_pps` —— H.264 图像参数集。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlH264Pps {
    /// Identifier of this picture parameter set.
    pub pic_parameter_set_id: u8,
    /// Identifier of the referenced sequence parameter set.
    pub seq_parameter_set_id: u8,
    /// Number of slice groups minus one.
    pub num_slice_groups_minus1: u8,
    /// Default active list-0 references minus one.
    pub num_ref_idx_l0_default_active_minus1: u8,
    /// Default active list-1 references minus one.
    pub num_ref_idx_l1_default_active_minus1: u8,
    /// Weighted bi-prediction mode identifier.
    pub weighted_bipred_idc: u8,
    /// Initial picture quantization parameter minus 26.
    pub pic_init_qp_minus26: i8,
    /// Initial QS parameter minus 26.
    pub pic_init_qs_minus26: i8,
    /// Chroma QP index offset.
    pub chroma_qp_index_offset: i8,
    /// Second chroma QP index offset.
    pub second_chroma_qp_index_offset: i8,
    /// Bitmask of `h264_pps_flag` values.
    pub flags: u16,
}

/// `struct v4l2_ctrl_h264_scaling_matrix` —— H.264 缩放矩阵。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlH264ScalingMatrix {
    /// Six 4x4 lists: intra Y/Cb/Cr then inter Y/Cb/Cr, in raster order.
    pub scaling_list_4x4: [[u8; 16]; 6],
    /// Six 8x8 lists: intra Y, inter Y, intra Cb, inter Cb, intra Cr, inter Cr.
    pub scaling_list_8x8: [[u8; 64]; 6],
}

/// `struct v4l2_h264_weight_factors` —— H.264 加权预测因子。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct H264WeightFactors {
    /// Luma prediction weights for reference lists 0 and 1.
    pub luma_weight: [i16; 32],
    /// Luma prediction offsets for reference lists 0 and 1.
    pub luma_offset: [i16; 32],
    /// Cb and Cr prediction weights for each reference.
    pub chroma_weight: [[i16; 2]; 32],
    /// Cb and Cr prediction offsets for each reference.
    pub chroma_offset: [[i16; 2]; 32],
}

/// `struct v4l2_ctrl_h264_pred_weights` —— H.264 加权预测表。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlH264PredWeights {
    /// Log2 denominator for luma weight factors.
    pub luma_log2_weight_denom: u16,
    /// Log2 denominator for chroma weight factors.
    pub chroma_log2_weight_denom: u16,
    /// Weight-factor tables for reference lists 0 and 1.
    pub weight_factors: [H264WeightFactors; 2],
}

/// `struct v4l2_h264_reference` —— H.264 图像参考。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct H264Reference {
    /// Reference field mode from `h264_field_ref`.
    pub fields: u8,
    /// Index into `CtrlH264DecodeParams::dpb`.
    pub index: u8,
}

/// `struct v4l2_ctrl_h264_slice_params` —— H.264 条带参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlH264SliceParams {
    /// Bit offset from the slice start to `slice_data()`.
    pub header_bit_size: u32,
    /// Macroblock address of the first macroblock in the slice.
    pub first_mb_in_slice: u32,
    /// Slice type code from `h264_slice_type`.
    pub slice_type: u8,
    /// Colour-plane identifier for separate-plane coding.
    pub colour_plane_id: u8,
    /// Redundant picture count from the slice header.
    pub redundant_pic_cnt: u8,
    /// CABAC initialization context index.
    pub cabac_init_idc: u8,
    /// Signed slice quantization-parameter delta.
    pub slice_qp_delta: i8,
    /// Signed slice QS delta for SP and SI slices.
    pub slice_qs_delta: i8,
    /// Deblocking filter disable mode.
    pub disable_deblocking_filter_idc: u8,
    /// Signed alpha/c0 deblocking offset divided by two.
    pub slice_alpha_c0_offset_div2: i8,
    /// Signed beta deblocking offset divided by two.
    pub slice_beta_offset_div2: i8,
    /// Active list-0 references for the slice minus one.
    pub num_ref_idx_l0_active_minus1: u8,
    /// Active list-1 references for the slice minus one.
    pub num_ref_idx_l1_active_minus1: u8,
    /// Reserved padding; callers must zero it.
    pub reserved: u8,
    /// Reference picture list 0 after per-slice modification.
    pub ref_pic_list0: [H264Reference; H264_REF_LIST_LEN],
    /// Reference picture list 1 after per-slice modification.
    pub ref_pic_list1: [H264Reference; H264_REF_LIST_LEN],
    /// Bitmask of `h264_slice_flag` values.
    pub flags: u32,
}

/// `struct v4l2_h264_dpb_entry` —— H.264 解码图像缓冲条目。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct H264DpbEntry {
    /// Capture-buffer timestamp in nanoseconds for the reference.
    pub reference_ts: u64,
    /// PicNum assigned during reference-list construction.
    pub pic_num: u32,
    /// H.264 frame number syntax element.
    pub frame_num: u16,
    /// Field-reference mode from `h264_field_ref`.
    pub fields: u8,
    /// Reserved padding; callers must zero it.
    pub reserved: [u8; 5],
    /// TopFieldOrderCnt value for the picture.
    pub top_field_order_cnt: i32,
    /// BottomFieldOrderCnt value for the picture.
    pub bottom_field_order_cnt: i32,
    /// Bitmask of `h264_dpb_entry_flag` values.
    pub flags: u32,
}

/// `struct v4l2_ctrl_h264_decode_params` —— H.264 解码参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlH264DecodeParams {
    /// Decoded picture buffer entries.
    pub dpb: [H264DpbEntry; H264_NUM_DPB_ENTRIES],
    /// NAL reference indicator for the current access unit.
    pub nal_ref_idc: u16,
    /// Frame number from the slice header.
    pub frame_num: u16,
    /// Top-field picture order count.
    pub top_field_order_cnt: i32,
    /// Bottom-field picture order count.
    pub bottom_field_order_cnt: i32,
    /// IDR picture identifier.
    pub idr_pic_id: u16,
    /// Least-significant bits of picture order count.
    pub pic_order_cnt_lsb: u16,
    /// Bottom-field POC delta.
    pub delta_pic_order_cnt_bottom: i32,
    /// First picture-order-count delta.
    pub delta_pic_order_cnt0: i32,
    /// Second picture-order-count delta.
    pub delta_pic_order_cnt1: i32,
    /// Size in bits of decoded-reference marking syntax.
    pub dec_ref_pic_marking_bit_size: u32,
    /// Size in bits of picture-order-count syntax.
    pub pic_order_cnt_bit_size: u32,
    /// Slice-group change cycle value.
    pub slice_group_change_cycle: u32,
    /// Reserved padding; callers must zero it.
    pub reserved: u32,
    /// Bitmask of `h264_decode_param_flag` values.
    pub flags: u32,
}

// ── FWHT ─────────────────────────────────────────────────

/// `V4L2_FWHT_VERSION` —— 当前 FWHT 版本。
pub const FWHT_VERSION: u32 = 3;

/// `V4L2_FWHT_FL_*` 标志（`_BITUL`，64 位）。
pub mod fwht_flag {
    /// Marks the FWHT frame as interlaced.
    pub const IS_INTERLACED: u64 = 1 << 0;
    /// Marks a bottom-first interlaced frame.
    pub const IS_BOTTOM_FIRST: u64 = 1 << 1;
    /// Marks a frame that contains only one field.
    pub const IS_ALTERNATE: u64 = 1 << 2;
    /// Selects the bottom field when `IS_ALTERNATE` is set.
    pub const IS_BOTTOM_FIELD: u64 = 1 << 3;
    /// Marks the Y' plane as uncompressed.
    pub const LUMA_IS_UNCOMPRESSED: u64 = 1 << 4;
    /// Marks the Cb plane as uncompressed.
    pub const CB_IS_UNCOMPRESSED: u64 = 1 << 5;
    /// Marks the Cr plane as uncompressed.
    pub const CR_IS_UNCOMPRESSED: u64 = 1 << 6;
    /// Uses full-height chroma planes.
    pub const CHROMA_FULL_HEIGHT: u64 = 1 << 7;
    /// Uses full-width chroma planes.
    pub const CHROMA_FULL_WIDTH: u64 = 1 << 8;
    /// Marks the alpha plane as uncompressed.
    pub const ALPHA_IS_UNCOMPRESSED: u64 = 1 << 9;
    /// Marks the FWHT frame as an intra frame.
    pub const I_FRAME: u64 = 1 << 10;
    /// Mask for the component-count-minus-one field.
    pub const COMPONENTS_NUM_MSK: u64 = 0x0007_0000;
    /// Bit offset of the component-count field.
    pub const COMPONENTS_NUM_OFFSET: u64 = 16;
    /// Mask for the two-bit pixel-encoding field.
    pub const PIXENC_MSK: u64 = 0x0018_0000;
    /// Bit offset of the pixel-encoding field.
    pub const PIXENC_OFFSET: u64 = 19;
    /// Encodes YUV pixel data.
    pub const PIXENC_YUV: u64 = 1 << 19;
    /// Encodes RGB pixel data.
    pub const PIXENC_RGB: u64 = 2 << 19;
    /// Encodes HSV pixel data.
    pub const PIXENC_HSV: u64 = 3 << 19;
}

/// `struct v4l2_ctrl_fwht_params` —— FWHT 参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlFwhtParams {
    /// Capture-buffer timestamp in nanoseconds for the backward ref.
    pub backward_ref_ts: u64,
    /// FWHT bitstream version; must equal `FWHT_VERSION`.
    pub version: u32,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Bitmask of `fwht_flag` values.
    pub flags: u32,
    /// V4L2 colorspace identifier for the frame.
    pub colorspace: u32,
    /// V4L2 transfer-function identifier.
    pub xfer_func: u32,
    /// V4L2 Y'CbCr encoding identifier.
    pub ycbcr_enc: u32,
    /// V4L2 quantization-range identifier.
    pub quantization: u32,
}

// ── VP8 ─────────────────────────────────────────────────

/// `V4L2_VP8_SEGMENT_FLAG_*`。
pub mod vp8_segment_flag {
    /// Enables segment-based VP8 adjustments.
    pub const ENABLED: u32 = 0x01;
    /// Updates the macroblock segment map.
    pub const UPDATE_MAP: u32 = 0x02;
    /// Updates per-segment quantizer and loop-filter deltas.
    pub const UPDATE_FEATURE_DATA: u32 = 0x04;
    /// Uses delta-coded segment adjustment values.
    pub const DELTA_VALUE_MODE: u32 = 0x08;
}

/// `struct v4l2_vp8_segment` —— VP8 分段调整参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Vp8Segment {
    /// Signed quantizer delta for each of four segments.
    pub quant_update: [i8; 4],
    /// Signed loop-filter-level delta for each segment.
    pub lf_update: [i8; 4],
    /// Branch probabilities for the segment-ID decoding tree.
    pub segment_probs: [u8; 3],
    /// Reserved padding; callers must zero it.
    pub padding: u8,
    /// Bitmask of `vp8_segment_flag` values.
    pub flags: u32,
}

/// `V4L2_VP8_LF_*` 标志。
pub mod vp8_lf_flag {
    /// Enables mode and reference loop-filter adjustments.
    pub const ADJ_ENABLE: u32 = 0x01;
    /// Updates the loop-filter adjustment deltas.
    pub const DELTA_UPDATE: u32 = 0x02;
    /// Selects the simple VP8 loop filter.
    pub const FILTER_TYPE_SIMPLE: u32 = 0x04;
}

/// `struct v4l2_vp8_loop_filter` —— VP8 环路滤波参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Vp8LoopFilter {
    /// Signed loop-filter deltas for four reference frames.
    pub ref_frm_delta: [i8; 4],
    /// Signed loop-filter deltas for four prediction modes.
    pub mb_mode_delta: [i8; 4],
    /// VP8 loop-filter sharpness level.
    pub sharpness_level: u8,
    /// VP8 loop-filter level.
    pub level: u8,
    /// Reserved padding; callers must zero it.
    pub padding: u16,
    /// Bitmask of `vp8_lf_flag` values.
    pub flags: u32,
}

/// `struct v4l2_vp8_quantization` —— VP8 量化索引。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Vp8Quantization {
    /// Luma AC quantization-table index.
    pub y_ac_qi: u8,
    /// Signed luma DC quantization delta.
    pub y_dc_delta: i8,
    /// Signed Y2-block DC quantization delta.
    pub y2_dc_delta: i8,
    /// Signed Y2-block AC quantization delta.
    pub y2_ac_delta: i8,
    /// Signed chroma DC quantization delta.
    pub uv_dc_delta: i8,
    /// Signed chroma AC quantization delta.
    pub uv_ac_delta: i8,
    /// Reserved padding; callers must zero it.
    pub padding: u16,
}

/// `V4L2_VP8_COEFF_PROB_CNT` / `V4L2_VP8_MV_PROB_CNT`。
pub const VP8_COEFF_PROB_CNT: usize = 11;
/// Number of motion-vector probabilities updated per reference.
pub const VP8_MV_PROB_CNT: usize = 19;

/// `struct v4l2_vp8_entropy` —— VP8 概率更新。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Vp8Entropy {
    /// Coefficient probability updates for the frame.
    pub coeff_probs: [[[[u8; VP8_COEFF_PROB_CNT]; 3]; 8]; 4],
    /// Luma intra-prediction probabilities.
    pub y_mode_probs: [u8; 4],
    /// Chroma intra-prediction probabilities.
    pub uv_mode_probs: [u8; 3],
    /// Motion-vector decoding probability updates.
    pub mv_probs: [[u8; VP8_MV_PROB_CNT]; 2],
    /// Reserved padding; callers must zero it.
    pub padding: [u8; 3],
}

/// `struct v4l2_vp8_entropy_coder_state` —— VP8 布尔熵编码器状态。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Vp8EntropyCoderState {
    /// Boolean entropy decoder `Range` state.
    pub range: u8,
    /// Boolean entropy decoder `Value` state.
    pub value: u8,
    /// Number of unread bits remaining in `value`.
    pub bit_count: u8,
    /// Reserved padding; callers must zero it.
    pub padding: u8,
}

/// `V4L2_VP8_FRAME_FLAG_*`。
pub mod vp8_frame_flag {
    /// Marks the frame as a VP8 key frame.
    pub const KEY_FRAME: u32 = 0x01;
    /// Marks the frame as using experimental bitstream features.
    pub const EXPERIMENTAL: u32 = 0x02;
    /// Indicates that the decoded frame should be displayed.
    pub const SHOW_FRAME: u32 = 0x04;
    /// Signals `mb_no_skip_coeff` for the frame.
    pub const MB_NO_SKIP_COEFF: u32 = 0x08;
    /// Selects the sign bias for the golden reference frame.
    pub const SIGN_BIAS_GOLDEN: u32 = 0x10;
    /// Selects the sign bias for the alternate reference frame.
    pub const SIGN_BIAS_ALT: u32 = 0x20;
}

/// `struct v4l2_ctrl_vp8_frame` —— VP8 帧参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlVp8Frame {
    /// VP8 segment-based adjustment parameters.
    pub segment: Vp8Segment,
    /// VP8 loop-filter parameters.
    pub lf: Vp8LoopFilter,
    /// VP8 quantization indices.
    pub quant: Vp8Quantization,
    /// VP8 probability updates.
    pub entropy: Vp8Entropy,
    /// Boolean entropy-coder state.
    pub coder_state: Vp8EntropyCoderState,
    /// Frame width in pixels.
    pub width: u16,
    /// Frame height in pixels.
    pub height: u16,
    /// Horizontal scaling factor from the frame header.
    pub horizontal_scale: u8,
    /// Vertical scaling factor from the frame header.
    pub vertical_scale: u8,
    /// Bitstream version from the VP8 frame header.
    pub version: u8,
    /// Probability that a macroblock is not skipped.
    pub prob_skip_false: u8,
    /// Probability that a macroblock is intra-coded.
    pub prob_intra: u8,
    /// Probability of using the last reference frame.
    pub prob_last: u8,
    /// Probability of using the golden reference frame.
    pub prob_gf: u8,
    /// Number of DCT coefficient partitions.
    pub num_dct_parts: u8,
    /// Size of the first partition in bytes.
    pub first_part_size: u32,
    /// Size of the first-partition header in bits.
    pub first_part_header_bits: u32,
    /// Sizes in bytes of each DCT coefficient partition.
    pub dct_part_sizes: [u32; 8],
    /// Capture-buffer timestamp in nanoseconds of the last frame.
    pub last_frame_ts: u64,
    /// Capture-buffer timestamp in nanoseconds of the golden frame.
    pub golden_frame_ts: u64,
    /// Capture-buffer timestamp in nanoseconds of the alternate frame.
    pub alt_frame_ts: u64,
    /// Bitmask of `vp8_frame_flag` values.
    pub flags: u64,
}

// ── MPEG-2 ───────────────────────────────────────────────

/// `V4L2_MPEG2_SEQ_FLAG_PROGRESSIVE`。
pub const MPEG2_SEQ_FLAG_PROGRESSIVE: u8 = 0x01;

/// `V4L2_MPEG2_PIC_CODING_TYPE_*`。
pub mod mpeg2_pic_coding_type {
    /// Intra-coded MPEG-2 picture.
    pub const I: u8 = 1;
    /// Forward-predicted MPEG-2 picture.
    pub const P: u8 = 2;
    /// Bi-directionally predicted MPEG-2 picture.
    pub const B: u8 = 3;
    /// DC-only MPEG-2 picture.
    pub const D: u8 = 4;
}

/// `V4L2_MPEG2_PIC_TOP_FIELD` / `V4L2_MPEG2_PIC_BOTTOM_FIELD` / `V4L2_MPEG2_PIC_FRAME`。
pub mod mpeg2_pic_field {
    /// Top-field MPEG-2 picture structure.
    pub const TOP: u8 = 0x1;
    /// Bottom-field MPEG-2 picture structure.
    pub const BOTTOM: u8 = 0x2;
    /// Frame-structured MPEG-2 picture.
    pub const FRAME: u8 = 0x3;
}

/// `V4L2_MPEG2_PIC_FLAG_*`。
pub mod mpeg2_pic_flag {
    /// Indicates that the top field is displayed first.
    pub const TOP_FIELD_FIRST: u32 = 0x0001;
    /// Indicates frame-based prediction and DCT.
    pub const FRAME_PRED_DCT: u32 = 0x0002;
    /// Indicates concealment motion vectors are present.
    pub const CONCEALMENT_MV: u32 = 0x0004;
    /// Selects a non-linear MPEG-2 quantizer scale.
    pub const Q_SCALE_TYPE: u32 = 0x0008;
    /// Uses the alternate intra VLC table.
    pub const INTRA_VLC: u32 = 0x0010;
    /// Uses the alternate zigzag scan order.
    pub const ALT_SCAN: u32 = 0x0020;
    /// Repeats the first displayed field.
    pub const REPEAT_FIRST: u32 = 0x0040;
    /// Marks the MPEG-2 picture as progressive.
    pub const PROGRESSIVE: u32 = 0x0080;
}

/// `struct v4l2_ctrl_mpeg2_sequence` —— MPEG-2 序列头。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlMpeg2Sequence {
    /// Combined horizontal-size value and extension.
    pub horizontal_size: u16,
    /// Combined vertical-size value and extension.
    pub vertical_size: u16,
    /// Combined video-buffering-verifier size value and extension.
    pub vbv_buffer_size: u32,
    /// MPEG-2 profile and level indication.
    pub profile_and_level_indication: u16,
    /// MPEG-2 chroma format code.
    pub chroma_format: u8,
    /// MPEG-2 sequence flags such as `MPEG2_SEQ_FLAG_PROGRESSIVE`.
    pub flags: u8,
}

/// `struct v4l2_ctrl_mpeg2_picture` —— MPEG-2 图像头。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlMpeg2Picture {
    /// Capture-buffer timestamp in nanoseconds for backward reference.
    pub backward_ref_ts: u64,
    /// Capture-buffer timestamp in nanoseconds for forward reference.
    pub forward_ref_ts: u64,
    /// Bitmask of `mpeg2_pic_flag` values.
    pub flags: u32,
    /// Four motion-vector range codes from the picture header.
    pub f_code: [[u8; 2]; 2],
    /// MPEG-2 picture type from `mpeg2_pic_coding_type`.
    pub picture_coding_type: u8,
    /// Picture structure from `mpeg2_pic_field`.
    pub picture_structure: u8,
    /// Intra DC coefficient precision.
    pub intra_dc_precision: u8,
    /// Reserved padding; callers must zero it.
    pub reserved: [u8; 5],
}

/// `struct v4l2_ctrl_mpeg2_quantisation` —— MPEG-2 量化矩阵。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlMpeg2Quantisation {
    /// Intra-frame quantization matrix in zigzag order.
    pub intra_quantiser_matrix: [u8; 64],
    /// Non-intra quantization matrix in zigzag order.
    pub non_intra_quantiser_matrix: [u8; 64],
    /// Chroma intra quantization matrix in zigzag order.
    pub chroma_intra_quantiser_matrix: [u8; 64],
    /// Chroma non-intra matrix in zigzag order.
    pub chroma_non_intra_quantiser_matrix: [u8; 64],
}

// ── HEVC ─────────────────────────────────────────────────

/// `enum v4l2_stateless_hevc_decode_mode` —— `V4L2_CID_STATELESS_HEVC_DECODE_MODE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatelessHevcDecodeMode {
    /// Decodes each input buffer as one HEVC slice segment.
    SliceBased = 0,
    /// Decodes each input buffer as a complete HEVC frame.
    FrameBased = 1,
}

/// `enum v4l2_stateless_hevc_start_code` —— `V4L2_CID_STATELESS_HEVC_START_CODE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatelessHevcStartCode {
    /// Coded HEVC buffers contain no start codes.
    None   = 0,
    /// Coded HEVC buffers use Annex-B start codes.
    AnnexB = 1,
}

/// `V4L2_HEVC_SLICE_TYPE_*`。
pub mod hevc_slice_type {
    /// Bi-predictive HEVC slice.
    pub const B: u8 = 0;
    /// Predicted HEVC slice.
    pub const P: u8 = 1;
    /// Intra-coded HEVC slice.
    pub const I: u8 = 2;
}

/// `V4L2_HEVC_SPS_FLAG_*`（64 位）。
pub mod hevc_sps_flag {
    /// Indicates separate colour-plane coding.
    pub const SEPARATE_COLOUR_PLANE: u64 = 1 << 0;
    /// Enables HEVC scaling lists.
    pub const SCALING_LIST_ENABLED: u64 = 1 << 1;
    /// Enables asymmetric motion partitions.
    pub const AMP_ENABLED: u64 = 1 << 2;
    /// Enables sample adaptive offset filtering.
    pub const SAMPLE_ADAPTIVE_OFFSET: u64 = 1 << 3;
    /// Enables linear PCM coding.
    pub const PCM_ENABLED: u64 = 1 << 4;
    /// Disables loop filtering for PCM samples.
    pub const PCM_LOOP_FILTER_DISABLED: u64 = 1 << 5;
    /// Indicates long-term reference pictures are present.
    pub const LONG_TERM_REF_PICS_PRESENT: u64 = 1 << 6;
    /// Enables temporal motion-vector prediction.
    pub const SPS_TEMPORAL_MVP_ENABLED: u64 = 1 << 7;
    /// Enables strong intra smoothing.
    pub const STRONG_INTRA_SMOOTHING_ENABLED: u64 = 1 << 8;
}

/// `struct v4l2_ctrl_hevc_sps` —— HEVC 序列参数集。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlHevcSps {
    /// Identifier of the referenced video parameter set.
    pub video_parameter_set_id: u8,
    /// Identifier of this sequence parameter set.
    pub seq_parameter_set_id: u8,
    /// Picture width in luma samples.
    pub pic_width_in_luma_samples: u16,
    /// Picture height in luma samples.
    pub pic_height_in_luma_samples: u16,
    /// Luma bit depth minus eight.
    pub bit_depth_luma_minus8: u8,
    /// Chroma bit depth minus eight.
    pub bit_depth_chroma_minus8: u8,
    /// Log2 maximum POC LSB minus four.
    pub log2_max_pic_order_cnt_lsb_minus4: u8,
    /// Maximum decoded-picture buffering minus one.
    pub sps_max_dec_pic_buffering_minus1: u8,
    /// Maximum number of reorder pictures.
    pub sps_max_num_reorder_pics: u8,
    /// Maximum latency increase plus one.
    pub sps_max_latency_increase_plus1: u8,
    /// Log2 minimum luma coding-block size minus three.
    pub log2_min_luma_coding_block_size_minus3: u8,
    /// Log2 coding-block size difference.
    pub log2_diff_max_min_luma_coding_block_size: u8,
    /// Log2 minimum luma transform size minus two.
    pub log2_min_luma_transform_block_size_minus2: u8,
    /// Log2 transform-block size difference.
    pub log2_diff_max_min_luma_transform_block_size: u8,
    /// Maximum inter transform hierarchy depth.
    pub max_transform_hierarchy_depth_inter: u8,
    /// Maximum intra transform hierarchy depth.
    pub max_transform_hierarchy_depth_intra: u8,
    /// Luma PCM sample bit depth minus one.
    pub pcm_sample_bit_depth_luma_minus1: u8,
    /// Chroma PCM sample bit depth minus one.
    pub pcm_sample_bit_depth_chroma_minus1: u8,
    /// Log2 minimum PCM block size minus three.
    pub log2_min_pcm_luma_coding_block_size_minus3: u8,
    /// Log2 PCM block size difference.
    pub log2_diff_max_min_pcm_luma_coding_block_size: u8,
    /// Number of short-term reference picture sets.
    pub num_short_term_ref_pic_sets: u8,
    /// Number of long-term reference pictures in the SPS.
    pub num_long_term_ref_pics_sps: u8,
    /// Chroma format identifier.
    pub chroma_format_idc: u8,
    /// Maximum number of sub-layers minus one.
    pub sps_max_sub_layers_minus1: u8,
    /// Reserved padding; callers must zero it.
    pub reserved: [u8; 6],
    /// Bitmask of `hevc_sps_flag` values.
    pub flags: u64,
}

/// `V4L2_HEVC_PPS_FLAG_*`（64 位）。
pub mod hevc_pps_flag {
    /// Enables dependent slice segments.
    pub const DEPENDENT_SLICE_SEGMENT_ENABLED: u64 = 1 << 0;
    /// Signals that the picture output flag is present.
    pub const OUTPUT_FLAG_PRESENT: u64 = 1 << 1;
    /// Enables sign-data hiding in CABAC.
    pub const SIGN_DATA_HIDING_ENABLED: u64 = 1 << 2;
    /// Signals that CABAC initialization is present.
    pub const CABAC_INIT_PRESENT: u64 = 1 << 3;
    /// Enables constrained intra prediction.
    pub const CONSTRAINED_INTRA_PRED: u64 = 1 << 4;
    /// Enables transform skip mode.
    pub const TRANSFORM_SKIP_ENABLED: u64 = 1 << 5;
    /// Enables coding-unit QP deltas.
    pub const CU_QP_DELTA_ENABLED: u64 = 1 << 6;
    /// Signals chroma QP offsets are present.
    pub const PPS_SLICE_CHROMA_QP_OFFSETS_PRESENT: u64 = 1 << 7;
    /// Enables weighted prediction.
    pub const WEIGHTED_PRED: u64 = 1 << 8;
    /// Enables weighted bi-prediction.
    pub const WEIGHTED_BIPRED: u64 = 1 << 9;
    /// Enables transform and quantization bypass.
    pub const TRANSQUANT_BYPASS_ENABLED: u64 = 1 << 10;
    /// Enables HEVC tiles.
    pub const TILES_ENABLED: u64 = 1 << 11;
    /// Enables wavefront entropy-coding synchronization.
    pub const ENTROPY_CODING_SYNC_ENABLED: u64 = 1 << 12;
    /// Enables loop filtering across tile boundaries.
    pub const LOOP_FILTER_ACROSS_TILES_ENABLED: u64 = 1 << 13;
    /// Enables loop filtering across slices.
    pub const PPS_LOOP_FILTER_ACROSS_SLICES_ENABLED: u64 = 1 << 14;
    /// Enables per-slice deblocking overrides.
    pub const DEBLOCKING_FILTER_OVERRIDE_ENABLED: u64 = 1 << 15;
    /// Disables deblocking filtering.
    pub const PPS_DISABLE_DEBLOCKING_FILTER: u64 = 1 << 16;
    /// Signals that reference-list modification is present.
    pub const LISTS_MODIFICATION_PRESENT: u64 = 1 << 17;
    /// Signals an extended slice-segment header.
    pub const SLICE_SEGMENT_HEADER_EXTENSION_PRESENT: u64 = 1 << 18;
    /// Signals deblocking-filter control parameters.
    pub const DEBLOCKING_FILTER_CONTROL_PRESENT: u64 = 1 << 19;
    /// Uses uniformly spaced HEVC tiles.
    pub const UNIFORM_SPACING: u64 = 1 << 20;
}

/// `struct v4l2_ctrl_hevc_pps` —— HEVC 图像参数集。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlHevcPps {
    /// Identifier of this picture parameter set.
    pub pic_parameter_set_id: u8,
    /// Number of extra slice-header bits.
    pub num_extra_slice_header_bits: u8,
    /// Default active list-0 references minus one.
    pub num_ref_idx_l0_default_active_minus1: u8,
    /// Default active list-1 references minus one.
    pub num_ref_idx_l1_default_active_minus1: u8,
    /// Initial quantization parameter minus 26.
    pub init_qp_minus26: i8,
    /// Coding-unit QP delta depth.
    pub diff_cu_qp_delta_depth: u8,
    /// Cb quantization-parameter offset.
    pub pps_cb_qp_offset: i8,
    /// Cr quantization-parameter offset.
    pub pps_cr_qp_offset: i8,
    /// Number of tile columns minus one.
    pub num_tile_columns_minus1: u8,
    /// Number of tile rows minus one.
    pub num_tile_rows_minus1: u8,
    /// Tile-column widths minus one, in coding-tree units.
    pub column_width_minus1: [u8; 20],
    /// Tile-row heights minus one, in coding-tree units.
    pub row_height_minus1: [u8; 22],
    /// Signed beta deblocking offset divided by two.
    pub pps_beta_offset_div2: i8,
    /// Signed tc deblocking offset divided by two.
    pub pps_tc_offset_div2: i8,
    /// Log2 parallel merge level minus two.
    pub log2_parallel_merge_level_minus2: u8,
    /// Reserved padding; callers must zero it.
    pub reserved: u8,
    /// Bitmask of `hevc_pps_flag` values.
    pub flags: u64,
}

/// `V4L2_HEVC_DPB_ENTRY_LONG_TERM_REFERENCE`。
pub const HEVC_DPB_ENTRY_LONG_TERM_REFERENCE: u8 = 0x01;

/// `V4L2_HEVC_SEI_PIC_STRUCT_*`。
pub mod hevc_sei_pic_struct {
    /// Progressive frame picture structure.
    pub const FRAME: u8 = 0;
    /// Top-field picture structure.
    pub const TOP_FIELD: u8 = 1;
    /// Bottom-field picture structure.
    pub const BOTTOM_FIELD: u8 = 2;
    /// Top field followed by bottom field.
    pub const TOP_BOTTOM: u8 = 3;
    /// Bottom field followed by top field.
    pub const BOTTOM_TOP: u8 = 4;
    /// Top, bottom, then top field.
    pub const TOP_BOTTOM_TOP: u8 = 5;
    /// Bottom, top, then bottom field.
    pub const BOTTOM_TOP_BOTTOM: u8 = 6;
    /// Frame repeated twice.
    pub const FRAME_DOUBLING: u8 = 7;
    /// Frame repeated three times.
    pub const FRAME_TRIPLING: u8 = 8;
    /// Top field paired with the previous bottom field.
    pub const TOP_PAIRED_PREVIOUS_BOTTOM: u8 = 9;
    /// Bottom field paired with the previous top field.
    pub const BOTTOM_PAIRED_PREVIOUS_TOP: u8 = 10;
    /// Top field paired with the next bottom field.
    pub const TOP_PAIRED_NEXT_BOTTOM: u8 = 11;
    /// Bottom field paired with the next top field.
    pub const BOTTOM_PAIRED_NEXT_TOP: u8 = 12;
}

/// `V4L2_HEVC_DPB_ENTRIES_NUM_MAX` —— 最大 DPB 条目数。
pub const HEVC_DPB_ENTRIES_NUM_MAX: usize = 16;

/// `struct v4l2_hevc_dpb_entry` —— HEVC 解码图像缓冲条目。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HevcDpbEntry {
    /// Capture-buffer timestamp in nanoseconds for the DPB picture.
    pub timestamp: u64,
    /// DPB entry flags such as `HEVC_DPB_ENTRY_LONG_TERM_REFERENCE`.
    pub flags: u8,
    /// Non-zero when the DPB entry stores a field picture.
    pub field_pic: u8,
    /// Reserved padding; callers must zero it.
    pub reserved: u16,
    /// Picture order count value for the DPB picture.
    pub pic_order_cnt_val: i32,
}

/// `struct v4l2_hevc_pred_weight_table` —— HEVC 加权预测参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HevcPredWeightTable {
    /// Signed luma weight deltas for list 0.
    pub delta_luma_weight_l0: [i8; HEVC_DPB_ENTRIES_NUM_MAX],
    /// Signed luma offsets for list 0.
    pub luma_offset_l0: [i8; HEVC_DPB_ENTRIES_NUM_MAX],
    /// Signed Cb/Cr weight deltas for list 0.
    pub delta_chroma_weight_l0: [[i8; 2]; HEVC_DPB_ENTRIES_NUM_MAX],
    /// Signed Cb/Cr offsets for list 0.
    pub chroma_offset_l0: [[i8; 2]; HEVC_DPB_ENTRIES_NUM_MAX],
    /// Signed luma weight deltas for list 1.
    pub delta_luma_weight_l1: [i8; HEVC_DPB_ENTRIES_NUM_MAX],
    /// Signed luma offsets for list 1.
    pub luma_offset_l1: [i8; HEVC_DPB_ENTRIES_NUM_MAX],
    /// Signed Cb/Cr weight deltas for list 1.
    pub delta_chroma_weight_l1: [[i8; 2]; HEVC_DPB_ENTRIES_NUM_MAX],
    /// Signed Cb/Cr offsets for list 1.
    pub chroma_offset_l1: [[i8; 2]; HEVC_DPB_ENTRIES_NUM_MAX],
    /// Log2 denominator for luma weights.
    pub luma_log2_weight_denom: u8,
    /// Signed chroma log2 weight-denominator delta.
    pub delta_chroma_log2_weight_denom: i8,
}

/// `V4L2_HEVC_SLICE_PARAMS_FLAG_*`（64 位）。
pub mod hevc_slice_params_flag {
    /// Enables SAO for luma samples.
    pub const SLICE_SAO_LUMA: u64 = 1 << 0;
    /// Enables SAO for chroma samples.
    pub const SLICE_SAO_CHROMA: u64 = 1 << 1;
    /// Enables temporal motion-vector prediction.
    pub const SLICE_TEMPORAL_MVP_ENABLED: u64 = 1 << 2;
    /// Forces list-1 motion-vector differences to zero.
    pub const MVD_L1_ZERO: u64 = 1 << 3;
    /// Indicates CABAC initialization is present.
    pub const CABAC_INIT: u64 = 1 << 4;
    /// Uses list 0 as the collocated-reference source.
    pub const COLLOCATED_FROM_L0: u64 = 1 << 5;
    /// Uses integer motion vectors.
    pub const USE_INTEGER_MV: u64 = 1 << 6;
    /// Disables deblocking for the slice.
    pub const SLICE_DEBLOCKING_FILTER_DISABLED: u64 = 1 << 7;
    /// Enables loop filtering across slices.
    pub const SLICE_LOOP_FILTER_ACROSS_SLICES_ENABLED: u64 = 1 << 8;
    /// Marks the slice as a dependent slice segment.
    pub const DEPENDENT_SLICE_SEGMENT: u64 = 1 << 9;
}

/// `struct v4l2_ctrl_hevc_slice_params` —— HEVC 条带参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlHevcSliceParams {
    /// Size of the coded slice NAL unit in bits.
    pub bit_size: u32,
    /// Byte offset of the slice data within the input buffer.
    pub data_byte_offset: u32,
    /// Number of entry-point offsets in the slice.
    pub num_entry_point_offsets: u32,
    /// HEVC NAL unit type.
    pub nal_unit_type: u8,
    /// Temporal identifier plus one from the NAL header.
    pub nuh_temporal_id_plus1: u8,
    /// HEVC slice type from `hevc_slice_type`.
    pub slice_type: u8,
    /// Colour-plane identifier for separate-plane coding.
    pub colour_plane_id: u8,
    /// Picture order count signaled in the slice header.
    pub slice_pic_order_cnt: i32,
    /// Active list-0 references minus one.
    pub num_ref_idx_l0_active_minus1: u8,
    /// Active list-1 references minus one.
    pub num_ref_idx_l1_active_minus1: u8,
    /// Reference index used for temporal collocation.
    pub collocated_ref_idx: u8,
    /// Five minus the maximum merge candidates.
    pub five_minus_max_num_merge_cand: u8,
    /// Signed slice quantization-parameter delta.
    pub slice_qp_delta: i8,
    /// Signed Cb quantization-parameter offset.
    pub slice_cb_qp_offset: i8,
    /// Signed Cr quantization-parameter offset.
    pub slice_cr_qp_offset: i8,
    /// Signed adaptive-quantization luma QP offset.
    pub slice_act_y_qp_offset: i8,
    /// Signed adaptive-quantization Cb QP offset.
    pub slice_act_cb_qp_offset: i8,
    /// Signed adaptive-quantization Cr QP offset.
    pub slice_act_cr_qp_offset: i8,
    /// Signed beta deblocking offset divided by two.
    pub slice_beta_offset_div2: i8,
    /// Signed tc deblocking offset divided by two.
    pub slice_tc_offset_div2: i8,
    /// Picture timing structure from `hevc_sei_pic_struct`.
    pub pic_struct: u8,
    /// Reserved padding; callers must zero it.
    pub reserved0: [u8; 3],
    /// Slice-segment address in coding-tree units.
    pub slice_segment_addr: u32,
    /// DPB indices referenced by list 0.
    pub ref_idx_l0: [u8; HEVC_DPB_ENTRIES_NUM_MAX],
    /// DPB indices referenced by list 1.
    pub ref_idx_l1: [u8; HEVC_DPB_ENTRIES_NUM_MAX],
    /// Short-term reference-picture-set size in bits.
    pub short_term_ref_pic_set_size: u16,
    /// Long-term reference-picture-set size in bits.
    pub long_term_ref_pic_set_size: u16,
    /// Weighted-prediction parameter table.
    pub pred_weight_table: HevcPredWeightTable,
    /// Reserved padding; callers must zero it.
    pub reserved1: [u8; 2],
    /// Bitmask of `hevc_slice_params_flag` values.
    pub flags: u64,
}

/// `V4L2_HEVC_DECODE_PARAM_FLAG_*`。
pub mod hevc_decode_param_flag {
    /// Marks the picture as an intra random-access picture.
    pub const IRAP_PIC: u32 = 0x1;
    /// Marks the picture as an IDR picture.
    pub const IDR_PIC: u32 = 0x2;
    /// Suppresses output of pictures preceding this one.
    pub const NO_OUTPUT_OF_PRIOR: u32 = 0x4;
}

/// `struct v4l2_ctrl_hevc_decode_params` —— HEVC 解码参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlHevcDecodeParams {
    /// Picture order count for the current picture.
    pub pic_order_cnt_val: i32,
    /// Short-term reference-picture-set size in bits.
    pub short_term_ref_pic_set_size: u16,
    /// Long-term reference-picture-set size in bits.
    pub long_term_ref_pic_set_size: u16,
    /// Number of active DPB entries.
    pub num_active_dpb_entries: u8,
    /// Number of short-term RPS references before the current picture.
    pub num_poc_st_curr_before: u8,
    /// Number of short-term RPS references after the current picture.
    pub num_poc_st_curr_after: u8,
    /// Number of long-term RPS references for the current picture.
    pub num_poc_lt_curr: u8,
    /// Short-term RPS references preceding the current picture.
    pub poc_st_curr_before: [u8; HEVC_DPB_ENTRIES_NUM_MAX],
    /// Short-term RPS references following the current picture.
    pub poc_st_curr_after: [u8; HEVC_DPB_ENTRIES_NUM_MAX],
    /// Long-term RPS references used by the current picture.
    pub poc_lt_curr: [u8; HEVC_DPB_ENTRIES_NUM_MAX],
    /// Number of delta POCs for the referenced RPS index.
    pub num_delta_pocs_of_ref_rps_idx: u8,
    /// Reserved padding; callers must zero it.
    pub reserved: [u8; 3],
    /// Active decoded picture buffer entries.
    pub dpb: [HevcDpbEntry; HEVC_DPB_ENTRIES_NUM_MAX],
    /// Bitmask of `hevc_decode_param_flag` values.
    pub flags: u64,
}

/// `struct v4l2_ctrl_hevc_scaling_matrix` —— HEVC 缩放列表参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlHevcScalingMatrix {
    /// Six 4x4 scaling lists.
    pub scaling_list_4x4: [[u8; 16]; 6],
    /// Six 8x8 scaling lists.
    pub scaling_list_8x8: [[u8; 64]; 6],
    /// Six 16x16 scaling lists.
    pub scaling_list_16x16: [[u8; 64]; 6],
    /// Two 32x32 scaling lists.
    pub scaling_list_32x32: [[u8; 64]; 2],
    /// DC coefficients for the six 16x16 lists.
    pub scaling_list_dc_coef_16x16: [u8; 6],
    /// DC coefficients for the two 32x32 lists.
    pub scaling_list_dc_coef_32x32: [u8; 2],
}

/// `V4L2_HEVC_EXT_SPS_ST_RPS_FLAG_INTER_REF_PIC_SET_PRED`。
pub const HEVC_EXT_SPS_ST_RPS_FLAG_INTER_REF_PIC_SET_PRED: u16 = 0x1;

/// `struct v4l2_ctrl_hevc_ext_sps_st_rps` —— HEVC 短期参考图像集参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlHevcExtSpsStRps {
    /// Delta RPS index minus one.
    pub delta_idx_minus1: u8,
    /// Sign of the inter-RPS delta.
    pub delta_rps_sign: u8,
    /// Number of negative reference pictures.
    pub num_negative_pics: u8,
    /// Number of positive reference pictures.
    pub num_positive_pics: u8,
    /// Bitmask of references used by the current picture.
    pub used_by_curr_pic: u32,
    /// Bitmask selecting delta-encoded RPS entries.
    pub use_delta_flag: u32,
    /// Absolute delta RPS minus one.
    pub abs_delta_rps_minus1: u16,
    /// Negative-reference POC deltas minus one.
    pub delta_poc_s0_minus1: [u16; 16],
    /// Positive-reference POC deltas minus one.
    pub delta_poc_s1_minus1: [u16; 16],
    /// Bitmask of extended short-term RPS flags.
    pub flags: u16,
}

/// `V4L2_HEVC_EXT_SPS_LT_RPS_FLAG_USED_LT`。
pub const HEVC_EXT_SPS_LT_RPS_FLAG_USED_LT: u16 = 0x1;

/// `struct v4l2_ctrl_hevc_ext_sps_lt_rps` —— HEVC 长期参考图像集参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlHevcExtSpsLtRps {
    /// POC least-significant bits for the long-term SPS reference.
    pub lt_ref_pic_poc_lsb_sps: u16,
    /// Flags such as `HEVC_EXT_SPS_LT_RPS_FLAG_USED_LT`.
    pub flags: u16,
}

// ── VP9 ─────────────────────────────────────────────────

/// `V4L2_VP9_LOOP_FILTER_FLAG_*`。
pub mod vp9_loop_filter_flag {
    /// Enables delta-coded loop-filter parameters.
    pub const DELTA_ENABLED: u8 = 0x1;
    /// Updates loop-filter deltas in the frame header.
    pub const DELTA_UPDATE: u8 = 0x2;
}

/// `struct v4l2_vp9_loop_filter` —— VP9 环路滤波参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Vp9LoopFilter {
    /// Signed loop-filter deltas for four reference frames.
    pub ref_deltas: [i8; 4],
    /// Signed loop-filter deltas for two prediction modes.
    pub mode_deltas: [i8; 2],
    /// Loop-filter level from the VP9 frame header.
    pub level: u8,
    /// Loop-filter sharpness from the VP9 frame header.
    pub sharpness: u8,
    /// Bitmask of `vp9_loop_filter_flag` values.
    pub flags: u8,
    /// Reserved padding; callers must zero it.
    pub reserved: [u8; 7],
}

/// `struct v4l2_vp9_quantization` —— VP9 量化参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Vp9Quantization {
    /// Base quantization index for the frame.
    pub base_q_idx: u8,
    /// Signed luma DC quantizer delta.
    pub delta_q_y_dc: i8,
    /// Signed chroma DC quantizer delta.
    pub delta_q_uv_dc: i8,
    /// Signed chroma AC quantizer delta.
    pub delta_q_uv_ac: i8,
    /// Reserved padding; callers must zero it.
    pub reserved: [u8; 4],
}

/// `V4L2_VP9_SEGMENTATION_FLAG_*`。
pub mod vp9_segmentation_flag {
    /// Enables VP9 segmentation.
    pub const ENABLED: u8 = 0x01;
    /// Updates the segmentation map.
    pub const UPDATE_MAP: u8 = 0x02;
    /// Reuses the previous segmentation map.
    pub const TEMPORAL_UPDATE: u8 = 0x04;
    /// Updates segment feature data.
    pub const UPDATE_DATA: u8 = 0x08;
    /// Uses absolute rather than delta segment values.
    pub const ABS_OR_DELTA_UPDATE: u8 = 0x10;
}

/// `V4L2_VP9_SEG_LVL_*`。
pub mod vp9_seg_lvl {
    /// Alternate-quantizer segment feature index.
    pub const ALT_Q: usize = 0;
    /// Alternate-loop-filter segment feature index.
    pub const ALT_L: usize = 1;
    /// Reference-frame segment feature index.
    pub const REF_FRAME: usize = 2;
    /// Segment-skip feature index.
    pub const SKIP: usize = 3;
    /// Number of VP9 segment features.
    pub const MAX: usize = 4;
}

/// `V4L2_VP9_SEGMENT_FEATURE_ENABLED_MASK`。
pub const VP9_SEGMENT_FEATURE_ENABLED_MASK: u8 = 0xf;

/// `V4L2_VP9_SEGMENT_FEATURE_ENABLED(id) = 1 << (id)`。
pub const fn vp9_segment_feature_enabled(id: usize) -> u8 {
    1 << id
}

/// `struct v4l2_vp9_segmentation` —— VP9 分段参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Vp9Segmentation {
    /// Signed feature values indexed by segment and feature.
    pub feature_data: [[i16; 4]; 8],
    /// Per-segment bitmask of enabled features.
    pub feature_enabled: [u8; 8],
    /// Segmentation tree probabilities.
    pub tree_probs: [u8; 7],
    /// Segmentation prediction probabilities.
    pub pred_probs: [u8; 3],
    /// Bitmask of `vp9_segmentation_flag` values.
    pub flags: u8,
    /// Reserved padding; callers must zero it.
    pub reserved: [u8; 5],
}

/// `V4L2_VP9_FRAME_FLAG_*`。
pub mod vp9_frame_flag {
    /// Marks the frame as a VP9 key frame.
    pub const KEY_FRAME: u32 = 0x001;
    /// Indicates that the frame should be displayed.
    pub const SHOW_FRAME: u32 = 0x002;
    /// Enables error-resilient decoding mode.
    pub const ERROR_RESILIENT: u32 = 0x004;
    /// Marks the frame as intra-only.
    pub const INTRA_ONLY: u32 = 0x008;
    /// Allows high-precision motion vectors.
    pub const ALLOW_HIGH_PREC_MV: u32 = 0x010;
    /// Refreshes saved entropy contexts after decoding.
    pub const REFRESH_FRAME_CTX: u32 = 0x020;
    /// Enables parallel decoding mode.
    pub const PARALLEL_DEC_MODE: u32 = 0x040;
    /// Indicates horizontal chroma subsampling.
    pub const X_SUBSAMPLING: u32 = 0x080;
    /// Indicates vertical chroma subsampling.
    pub const Y_SUBSAMPLING: u32 = 0x100;
    /// Uses full-range color values.
    pub const COLOR_RANGE_FULL_SWING: u32 = 0x200;
}

/// `V4L2_VP9_SIGN_BIAS_*`。
pub mod vp9_sign_bias {
    /// Sign bias for the last reference frame.
    pub const LAST: u8 = 0x1;
    /// Sign bias for the golden reference frame.
    pub const GOLDEN: u8 = 0x2;
    /// Sign bias for the alternate reference frame.
    pub const ALT: u8 = 0x4;
}

/// `V4L2_VP9_RESET_FRAME_CTX_*`。
pub mod vp9_reset_frame_ctx {
    /// Keeps all VP9 frame contexts.
    pub const NONE: u8 = 0;
    /// Resets the context selected by `frame_context_idx`.
    pub const SPEC: u8 = 1;
    /// Resets all VP9 frame contexts.
    pub const ALL: u8 = 2;
}

/// `V4L2_VP9_INTERP_FILTER_*`。
pub mod vp9_interp_filter {
    /// Eight-tap regular interpolation filter.
    pub const EIGHTTAP: u8 = 0;
    /// Eight-tap smooth interpolation filter.
    pub const EIGHTTAP_SMOOTH: u8 = 1;
    /// Eight-tap sharp interpolation filter.
    pub const EIGHTTAP_SHARP: u8 = 2;
    /// Bilinear interpolation filter.
    pub const BILINEAR: u8 = 3;
    /// Selects the interpolation filter per block.
    pub const SWITCHABLE: u8 = 4;
}

/// `V4L2_VP9_REFERENCE_MODE_*`。
pub mod vp9_reference_mode {
    /// Uses only single-reference prediction.
    pub const SINGLE_REFERENCE: u8 = 0;
    /// Uses only compound prediction.
    pub const COMPOUND_REFERENCE: u8 = 1;
    /// Selects single or compound prediction per block.
    pub const SELECT: u8 = 2;
}

/// `V4L2_VP9_PROFILE_MAX`。
pub const VP9_PROFILE_MAX: u8 = 3;

/// `V4L2_VP9_NUM_FRAME_CTX`。
pub const VP9_NUM_FRAME_CTX: usize = 4;

/// `V4L2_VP9_TX_MODE_*`。
pub mod vp9_tx_mode {
    /// Restricts transforms to 4x4.
    pub const ONLY_4X4: u8 = 0;
    /// Allows transforms up to 8x8.
    pub const ALLOW_8X8: u8 = 1;
    /// Allows transforms up to 16x16.
    pub const ALLOW_16X16: u8 = 2;
    /// Allows transforms up to 32x32.
    pub const ALLOW_32X32: u8 = 3;
    /// Selects the transform size per block.
    pub const SELECT: u8 = 4;
}

/// `struct v4l2_ctrl_vp9_frame` —— VP9 帧解码控制。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlVp9Frame {
    /// VP9 loop-filter parameters.
    pub lf: Vp9LoopFilter,
    /// VP9 quantization parameters.
    pub quant: Vp9Quantization,
    /// VP9 segmentation parameters.
    pub seg: Vp9Segmentation,
    /// Bitmask of `vp9_frame_flag` values.
    pub flags: u32,
    /// Compressed header size in bytes.
    pub compressed_header_size: u16,
    /// Uncompressed header size in bytes.
    pub uncompressed_header_size: u16,
    /// Coded frame width in pixels minus one.
    pub frame_width_minus_1: u16,
    /// Coded frame height in pixels minus one.
    pub frame_height_minus_1: u16,
    /// Render width in pixels minus one.
    pub render_width_minus_1: u16,
    /// Render height in pixels minus one.
    pub render_height_minus_1: u16,
    /// Capture-buffer timestamp in nanoseconds of the last frame.
    pub last_frame_ts: u64,
    /// Capture-buffer timestamp in nanoseconds of the golden frame.
    pub golden_frame_ts: u64,
    /// Capture-buffer timestamp in nanoseconds of the alternate frame.
    pub alt_frame_ts: u64,
    /// Bitmask of `vp9_sign_bias` values.
    pub ref_frame_sign_bias: u8,
    /// Frame-context reset mode from `vp9_reset_frame_ctx`.
    pub reset_frame_context: u8,
    /// Frame-context index used for entropy decoding.
    pub frame_context_idx: u8,
    /// VP9 profile number.
    pub profile: u8,
    /// Bit depth per color sample.
    pub bit_depth: u8,
    /// Interpolation filter from `vp9_interp_filter`.
    pub interpolation_filter: u8,
    /// Log2 number of tile columns.
    pub tile_cols_log2: u8,
    /// Log2 number of tile rows.
    pub tile_rows_log2: u8,
    /// Reference mode from `vp9_reference_mode`.
    pub reference_mode: u8,
    /// Reserved padding; callers must zero it.
    pub reserved: [u8; 7],
}

/// `struct v4l2_vp9_mv_probs` —— VP9 运动矢量概率更新。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Vp9MvProbs {
    /// Joint motion-vector probability updates.
    pub joint: [u8; 3],
    /// Motion-vector sign probability updates.
    pub sign: [u8; 2],
    /// Motion-vector class probability updates.
    pub classes: [[u8; 10]; 2],
    /// Class-0 motion-vector bit probability updates.
    pub class0_bit: [u8; 2],
    /// Per-class motion-vector bit probability updates.
    pub bits: [[u8; 10]; 2],
    /// Class-0 fractional motion-vector probability updates.
    pub class0_fr: [[[u8; 3]; 2]; 2],
    /// Fractional motion-vector probability updates.
    pub fr: [[u8; 3]; 2],
    /// Class-0 high-precision motion-vector probability updates.
    pub class0_hp: [u8; 2],
    /// High-precision motion-vector probability updates.
    pub hp: [u8; 2],
}

/// `struct v4l2_ctrl_vp9_compressed_hdr` —— VP9 压缩头概率更新控制。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlVp9CompressedHdr {
    /// Transform-mode probability updates.
    pub tx_mode: u8,
    /// 8x8 transform-size probability updates.
    pub tx8: [[u8; 1]; 2],
    /// 16x16 transform-size probability updates.
    pub tx16: [[u8; 2]; 2],
    /// 32x32 transform-size probability updates.
    pub tx32: [[u8; 3]; 2],
    /// Coefficient token probability updates.
    pub coef: [[[[[u8; 3]; 6]; 6]; 2]; 4],
    /// Skip-flag probability updates.
    pub skip: [u8; 3],
    /// Inter-prediction mode probability updates.
    pub inter_mode: [[u8; 3]; 7],
    /// Interpolation-filter probability updates.
    pub interp_filter: [[u8; 2]; 4],
    /// Inter-versus-intra probability updates.
    pub is_inter: [u8; 4],
    /// Compound-mode probability updates.
    pub comp_mode: [u8; 5],
    /// Single-reference probability updates.
    pub single_ref: [[u8; 2]; 5],
    /// Compound-reference probability updates.
    pub comp_ref: [u8; 5],
    /// Luma intra-prediction mode probability updates.
    pub y_mode: [[u8; 9]; 4],
    /// Chroma intra-prediction mode probability updates.
    pub uv_mode: [[u8; 9]; 10],
    /// Partition probability updates.
    pub partition: [[u8; 3]; 16],
    /// Motion-vector probability updates.
    pub mv: Vp9MvProbs,
}

// ── AV1 ─────────────────────────────────────────────────

/// AV1 常量。
pub mod av1 {
    /// Total AV1 reference slots, including the intra slot.
    pub const TOTAL_REFS_PER_FRAME: usize = 8;
    /// Maximum number of CDEF strength entries per plane.
    pub const CDEF_MAX: usize = 8;
    /// Maximum number of AV1 color planes.
    pub const NUM_PLANES_MAX: usize = 3;
    /// Maximum number of AV1 segmentation classes.
    pub const MAX_SEGMENTS: usize = 8;
    /// Maximum number of AV1 operating points.
    pub const MAX_OPERATING_POINTS: usize = 32;
    /// Number of inter reference frames used by an AV1 frame.
    pub const REFS_PER_FRAME: usize = 7;
    /// Maximum number of luma film-grain scaling points.
    pub const MAX_NUM_Y_POINTS: usize = 16;
    /// Maximum number of Cb film-grain scaling points.
    pub const MAX_NUM_CB_POINTS: usize = 16;
    /// Maximum number of Cr film-grain scaling points.
    pub const MAX_NUM_CR_POINTS: usize = 16;
    /// Number of autoregressive film-grain coefficients per plane.
    pub const AR_COEFFS_SIZE: usize = 25;
    /// Maximum number of color planes in an AV1 frame.
    pub const MAX_NUM_PLANES: usize = 3;
    /// Maximum number of AV1 tile columns.
    pub const MAX_TILE_COLS: usize = 64;
    /// Maximum number of AV1 tile rows.
    pub const MAX_TILE_ROWS: usize = 64;
    /// Maximum number of tiles in an AV1 frame.
    pub const MAX_TILE_COUNT: usize = 512;
}

/// `V4L2_AV1_SEQUENCE_FLAG_*`。
pub mod av1_sequence_flag {
    /// Marks the sequence as a still picture.
    pub const STILL_PICTURE: u32 = 0x0000_0001;
    /// Enables 128x128 superblocks.
    pub const USE_128X128_SUPERBLOCK: u32 = 0x0000_0002;
    /// Enables filter-intra prediction modes.
    pub const ENABLE_FILTER_INTRA: u32 = 0x0000_0004;
    /// Enables the intra edge filter.
    pub const ENABLE_INTRA_EDGE_FILTER: u32 = 0x0000_0008;
    /// Enables inter-intra compound prediction.
    pub const ENABLE_INTERINTRA_COMPOUND: u32 = 0x0000_0010;
    /// Enables masked compound prediction.
    pub const ENABLE_MASKED_COMPOUND: u32 = 0x0000_0020;
    /// Enables warped motion compensation.
    pub const ENABLE_WARPED_MOTION: u32 = 0x0000_0040;
    /// Enables dual interpolation filters.
    pub const ENABLE_DUAL_FILTER: u32 = 0x0000_0080;
    /// Enables frame order hints.
    pub const ENABLE_ORDER_HINT: u32 = 0x0000_0100;
    /// Enables joint compound prediction.
    pub const ENABLE_JNT_COMP: u32 = 0x0000_0200;
    /// Enables reference-frame motion-vector projection.
    pub const ENABLE_REF_FRAME_MVS: u32 = 0x0000_0400;
    /// Enables super-resolution coding.
    pub const ENABLE_SUPERRES: u32 = 0x0000_0800;
    /// Enables constrained directional enhancement filtering.
    pub const ENABLE_CDEF: u32 = 0x0000_1000;
    /// Enables loop restoration.
    pub const ENABLE_RESTORATION: u32 = 0x0000_2000;
    /// Encodes monochrome video with one plane.
    pub const MONO_CHROME: u32 = 0x0000_4000;
    /// Uses full-range rather than studio-range color.
    pub const COLOR_RANGE: u32 = 0x0000_8000;
    /// Indicates horizontal chroma subsampling.
    pub const SUBSAMPLING_X: u32 = 0x0001_0000;
    /// Indicates vertical chroma subsampling.
    pub const SUBSAMPLING_Y: u32 = 0x0002_0000;
    /// Indicates film-grain parameters are present.
    pub const FILM_GRAIN_PARAMS_PRESENT: u32 = 0x0004_0000;
    /// Allows separate U and V quantizer deltas.
    pub const SEPARATE_UV_DELTA_Q: u32 = 0x0008_0000;
}

/// `struct v4l2_ctrl_av1_sequence` —— AV1 序列头 OBU。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlAv1Sequence {
    /// Bitmask of `av1_sequence_flag` values.
    pub flags: u32,
    /// AV1 sequence profile: 0 Main, 1 High, or 2 Professional.
    pub seq_profile: u8,
    /// Number of order-hint bits in the sequence header.
    pub order_hint_bits: u8,
    /// Bit depth per color sample.
    pub bit_depth: u8,
    /// Reserved padding; callers must zero it.
    pub reserved: u8,
    /// Maximum frame width in pixels minus one.
    pub max_frame_width_minus_1: u16,
    /// Maximum frame height in pixels minus one.
    pub max_frame_height_minus_1: u16,
}

/// `struct v4l2_ctrl_av1_tile_group_entry` —— AV1 tile group 条目。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlAv1TileGroupEntry {
    /// Byte offset of the tile data in the coded buffer.
    pub tile_offset: u32,
    /// Encoded tile size in bytes.
    pub tile_size: u32,
    /// Tile row index.
    pub tile_row: u32,
    /// Tile column index.
    pub tile_col: u32,
}

/// `enum v4l2_av1_warp_model` —— AV1 warp 模型。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av1WarpModel {
    /// Uses the identity warp model.
    Identity    = 0,
    /// Uses a translation-only warp model.
    Translation = 1,
    /// Uses rotation, zoom, and translation warp parameters.
    Rotzoom     = 2,
    /// Uses the full affine warp model.
    Affine      = 3,
}

/// `enum v4l2_av1_reference_frame` —— AV1 参考帧。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av1ReferenceFrame {
    /// Reference slot 0, representing an intra frame.
    IntraFrame   = 0,
    /// Reference slot 1, the most recent frame.
    LastFrame    = 1,
    /// Reference slot 2, the second most recent frame.
    Last2Frame   = 2,
    /// Reference slot 3, the third most recent frame.
    Last3Frame   = 3,
    /// Reference slot 4, the golden frame.
    GoldenFrame  = 4,
    /// Reference slot 5, the backward-reference frame.
    BwdrefFrame  = 5,
    /// Reference slot 6, the second alternate-reference frame.
    Altref2Frame = 6,
    /// Reference slot 7, the alternate-reference frame.
    AltrefFrame  = 7,
}

/// `V4L2_AV1_GLOBAL_MOTION_FLAG_*`。
pub mod av1_global_motion_flag {
    /// Marks the reference as using global motion.
    pub const IS_GLOBAL: u8 = 0x1;
    /// Includes rotation and zoom in the global-motion model.
    pub const IS_ROT_ZOOM: u8 = 0x2;
    /// Uses the translation-only global-motion model.
    pub const IS_TRANSLATION: u8 = 0x4;
}

/// `V4L2_AV1_GLOBAL_MOTION_IS_INVALID(ref) = 1 << (ref)`。
pub const fn av1_global_motion_is_invalid(reference: usize) -> u32 {
    1 << reference
}

/// `struct v4l2_av1_global_motion` —— AV1 全局运动参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Av1GlobalMotion {
    /// Per-reference bitmask of `av1_global_motion_flag` values.
    pub flags: [u8; av1::TOTAL_REFS_PER_FRAME],
    /// Per-reference global-motion warp model.
    pub type_: [Av1WarpModel; av1::TOTAL_REFS_PER_FRAME],
    /// Per-reference global-motion model parameters.
    pub params: [[i32; 6]; av1::TOTAL_REFS_PER_FRAME],
    /// Bitmask of invalid references from `av1_global_motion_is_invalid`.
    pub invalid: u8,
    /// Reserved padding; callers must zero it.
    pub reserved: [u8; 3],
}

/// `enum v4l2_av1_frame_restoration_type` —— AV1 帧恢复类型。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av1FrameRestorationType {
    /// Disables loop restoration for the plane.
    None       = 0,
    /// Uses the Wiener loop-restoration filter.
    Wiener     = 1,
    /// Uses self-guided projection restoration.
    Sgrproj    = 2,
    /// Selects Wiener or self-guided restoration per block.
    Switchable = 3,
}

/// `V4L2_AV1_LOOP_RESTORATION_FLAG_*`。
pub mod av1_loop_restoration_flag {
    /// Indicates that luma loop restoration is used.
    pub const USES_LR: u8 = 0x1;
    /// Indicates that chroma loop restoration is used.
    pub const USES_CHROMA_LR: u8 = 0x2;
}

/// `struct v4l2_av1_loop_restoration` —— AV1 环路恢复参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Av1LoopRestoration {
    /// Bitmask of `av1_loop_restoration_flag` values.
    pub flags: u8,
    /// Luma loop-restoration unit-size shift.
    pub lr_unit_shift: u8,
    /// Chroma loop-restoration unit-size shift.
    pub lr_uv_shift: u8,
    /// Reserved padding; callers must zero it.
    pub reserved: u8,
    /// Restoration filter selected for each plane.
    pub frame_restoration_type: [Av1FrameRestorationType; av1::NUM_PLANES_MAX],
    /// Loop-restoration unit size for each plane.
    pub loop_restoration_size: [u32; av1::MAX_NUM_PLANES],
}

/// `struct v4l2_av1_cdef` —— AV1 CDEF 参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Av1Cdef {
    /// CDEF damping value minus three.
    pub damping_minus_3: u8,
    /// Number of bits used for CDEF strengths.
    pub bits: u8,
    /// Primary CDEF strengths for luma.
    pub y_pri_strength: [u8; av1::CDEF_MAX],
    /// Secondary CDEF strengths for luma.
    pub y_sec_strength: [u8; av1::CDEF_MAX],
    /// Primary CDEF strengths for chroma.
    pub uv_pri_strength: [u8; av1::CDEF_MAX],
    /// Secondary CDEF strengths for chroma.
    pub uv_sec_strength: [u8; av1::CDEF_MAX],
}

/// `V4L2_AV1_SEGMENTATION_FLAG_*`。
pub mod av1_segmentation_flag {
    /// Enables AV1 segmentation.
    pub const ENABLED: u8 = 0x1;
    /// Updates the segmentation map.
    pub const UPDATE_MAP: u8 = 0x2;
    /// Reuses the previous segmentation map.
    pub const TEMPORAL_UPDATE: u8 = 0x4;
    /// Updates segment feature data.
    pub const UPDATE_DATA: u8 = 0x8;
    /// Signals that segment IDs precede skip-mode parsing.
    pub const SEG_ID_PRE_SKIP: u8 = 0x10;
}

/// `enum v4l2_av1_segment_feature` —— AV1 段特性索引。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av1SegmentFeature {
    /// Alternate quantizer segment feature.
    AltQ        = 0,
    /// Alternate vertical-luma loop-filter level segment feature.
    AltLfYV     = 1,
    /// Reference-frame selection segment feature.
    RefFrame    = 5,
    /// Reference-skip mode segment feature.
    RefSkip     = 6,
    /// Global-motion reference segment feature.
    RefGlobalmv = 7,
    /// Number of AV1 segment features.
    Max         = 8,
}

/// `V4L2_AV1_SEGMENT_FEATURE_ENABLED(id) = 1 << (id)`。
pub const fn av1_segment_feature_enabled(id: usize) -> u32 {
    1 << id
}

/// `struct v4l2_av1_segmentation` —— AV1 分段参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Av1Segmentation {
    /// Bitmask of `av1_segmentation_flag` values.
    pub flags: u8,
    /// Index of the last active segment.
    pub last_active_seg_id: u8,
    /// Per-segment bitmask of enabled AV1 segment features.
    pub feature_enabled: [u8; av1::MAX_SEGMENTS],
    /// Signed feature values indexed by segment and feature.
    pub feature_data: [[i16; av1::MAX_SEGMENTS]; av1::MAX_SEGMENTS],
}

/// `V4L2_AV1_LOOP_FILTER_FLAG_*`。
pub mod av1_loop_filter_flag {
    /// Enables delta loop-filter parameters.
    pub const DELTA_ENABLED: u8 = 0x1;
    /// Updates loop-filter deltas in the frame header.
    pub const DELTA_UPDATE: u8 = 0x2;
    /// Signals that delta loop-filter values are present.
    pub const DELTA_LF_PRESENT: u8 = 0x4;
    /// Enables multiple delta loop-filter values.
    pub const DELTA_LF_MULTI: u8 = 0x8;
}

/// `struct v4l2_av1_loop_filter` —— AV1 环路滤波参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Av1LoopFilter {
    /// Bitmask of `av1_loop_filter_flag` values.
    pub flags: u8,
    /// Four loop-filter levels parsed from the frame header.
    pub level: [u8; 4],
    /// Loop-filter sharpness level.
    pub sharpness: u8,
    /// Per-reference signed loop-filter deltas.
    pub ref_deltas: [i8; av1::TOTAL_REFS_PER_FRAME],
    /// Signed mode-dependent loop-filter deltas.
    pub mode_deltas: [i8; 2],
    /// Resolution of delta loop-filter values.
    pub delta_lf_res: u8,
}

/// `V4L2_AV1_QUANTIZATION_FLAG_*`。
pub mod av1_quantization_flag {
    /// Uses separate U and V quantizer deltas.
    pub const DIFF_UV_DELTA: u8 = 0x1;
    /// Enables quantization matrices.
    pub const USING_QMATRIX: u8 = 0x2;
    /// Signals that delta quantizer values are present.
    pub const DELTA_Q_PRESENT: u8 = 0x4;
}

/// `struct v4l2_av1_quantization` —— AV1 量化参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Av1Quantization {
    /// Bitmask of `av1_quantization_flag` values.
    pub flags: u8,
    /// Base quantizer index for the frame.
    pub base_q_idx: u8,
    /// Signed luma DC quantizer delta.
    pub delta_q_y_dc: i8,
    /// Signed Cb DC quantizer delta.
    pub delta_q_u_dc: i8,
    /// Signed Cb AC quantizer delta.
    pub delta_q_u_ac: i8,
    /// Signed Cr DC quantizer delta.
    pub delta_q_v_dc: i8,
    /// Signed Cr AC quantizer delta.
    pub delta_q_v_ac: i8,
    /// Quantization-matrix index for luma.
    pub qm_y: u8,
    /// Quantization-matrix index for Cb.
    pub qm_u: u8,
    /// Quantization-matrix index for Cr.
    pub qm_v: u8,
    /// Resolution of delta quantizer values.
    pub delta_q_res: u8,
}

/// `V4L2_AV1_TILE_INFO_FLAG_UNIFORM_TILE_SPACING`。
pub const AV1_TILE_INFO_FLAG_UNIFORM_TILE_SPACING: u8 = 0x1;

/// `struct v4l2_av1_tile_info` —— AV1 tile 信息。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Av1TileInfo {
    /// Tile-info flags such as `AV1_TILE_INFO_FLAG_UNIFORM_TILE_SPACING`.
    pub flags: u8,
    /// Tile identifier used for context updates.
    pub context_update_tile_id: u8,
    /// Number of tile columns.
    pub tile_cols: u8,
    /// Number of tile rows.
    pub tile_rows: u8,
    /// Mode-info column where each tile begins.
    pub mi_col_starts: [u32; av1::MAX_TILE_COLS + 1],
    /// Mode-info row where each tile begins.
    pub mi_row_starts: [u32; av1::MAX_TILE_ROWS + 1],
    /// Tile-column widths in superblocks minus one.
    pub width_in_sbs_minus_1: [u32; av1::MAX_TILE_COLS],
    /// Tile-row heights in superblocks minus one.
    pub height_in_sbs_minus_1: [u32; av1::MAX_TILE_ROWS],
    /// Size in bytes of tile-size fields.
    pub tile_size_bytes: u8,
    /// Reserved padding; callers must zero it.
    pub reserved: [u8; 3],
}

/// `enum v4l2_av1_frame_type` —— AV1 帧类型。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av1FrameType {
    /// Coded AV1 key frame.
    KeyFrame       = 0,
    /// Coded AV1 inter frame.
    InterFrame     = 1,
    /// Coded AV1 intra-only frame.
    IntraOnlyFrame = 2,
    /// Coded AV1 switch frame.
    SwitchFrame    = 3,
}

/// `enum v4l2_av1_interpolation_filter` —— AV1 插值滤波器类型。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av1InterpolationFilter {
    /// Eight-tap regular interpolation filter.
    Eighttap       = 0,
    /// Eight-tap smooth interpolation filter.
    EighttapSmooth = 1,
    /// Eight-tap sharp interpolation filter.
    EighttapSharp  = 2,
    /// Bilinear interpolation filter.
    Bilinear       = 3,
    /// Selects the interpolation filter per block.
    Switchable     = 4,
}

/// `enum v4l2_av1_tx_mode` —— AV1 变换模式。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av1TxMode {
    /// Restricts the frame to 4x4 transforms.
    Only4x4 = 0,
    /// Allows the largest transform size selected by the encoder.
    Largest = 1,
    /// Signals the transform size per block.
    Select  = 2,
}

/// `V4L2_AV1_FRAME_FLAG_*`。
pub mod av1_frame_flag {
    /// Indicates that the frame should be displayed.
    pub const SHOW_FRAME: u32 = 0x0000_0001;
    /// Marks the frame as showable by a later frame.
    pub const SHOWABLE_FRAME: u32 = 0x0000_0002;
    /// Enables AV1 error-resilient mode.
    pub const ERROR_RESILIENT_MODE: u32 = 0x0000_0004;
    /// Disables CDF probability updates.
    pub const DISABLE_CDF_UPDATE: u32 = 0x0000_0008;
    /// Allows screen-content coding tools.
    pub const ALLOW_SCREEN_CONTENT_TOOLS: u32 = 0x0000_0010;
    /// Forces integer motion vectors.
    pub const FORCE_INTEGER_MV: u32 = 0x0000_0020;
    /// Allows intra block copy.
    pub const ALLOW_INTRABC: u32 = 0x0000_0040;
    /// Enables super-resolution for the frame.
    pub const USE_SUPERRES: u32 = 0x0000_0080;
    /// Allows high-precision motion vectors.
    pub const ALLOW_HIGH_PRECISION_MV: u32 = 0x0000_0100;
    /// Allows switching motion modes per block.
    pub const IS_MOTION_MODE_SWITCHABLE: u32 = 0x0000_0200;
    /// Uses reference-frame motion vectors.
    pub const USE_REF_FRAME_MVS: u32 = 0x0000_0400;
    /// Disables frame-end CDF updates.
    pub const DISABLE_FRAME_END_UPDATE_CDF: u32 = 0x0000_0800;
    /// Allows warped motion compensation.
    pub const ALLOW_WARPED_MOTION: u32 = 0x0000_1000;
    /// Allows reference frame selection.
    pub const REFERENCE_SELECT: u32 = 0x0000_2000;
    /// Uses the reduced transform set.
    pub const REDUCED_TX_SET: u32 = 0x0000_4000;
    /// Allows skip mode.
    pub const SKIP_MODE_ALLOWED: u32 = 0x0000_8000;
    /// Signals skip-mode parameters are present.
    pub const SKIP_MODE_PRESENT: u32 = 0x0001_0000;
    /// Overrides the sequence frame size.
    pub const FRAME_SIZE_OVERRIDE: u32 = 0x0002_0000;
    /// Signals buffer-removal times are present.
    pub const BUFFER_REMOVAL_TIME_PRESENT: u32 = 0x0004_0000;
    /// Uses short reference-frame signaling.
    pub const FRAME_REFS_SHORT_SIGNALING: u32 = 0x0008_0000;
}

/// `struct v4l2_ctrl_av1_frame` —— AV1 帧头 OBU。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlAv1Frame {
    /// AV1 tile layout and sizing information.
    pub tile_info: Av1TileInfo,
    /// AV1 quantization parameters.
    pub quantization: Av1Quantization,
    /// Super-resolution denominator from the frame header.
    pub superres_denom: u8,
    /// AV1 segmentation parameters.
    pub segmentation: Av1Segmentation,
    /// AV1 loop-filter parameters.
    pub loop_filter: Av1LoopFilter,
    /// AV1 constrained directional enhancement parameters.
    pub cdef: Av1Cdef,
    /// Reference-frame indices used by the two skip modes.
    pub skip_mode_frame: [u8; 2],
    /// Primary reference frame index.
    pub primary_ref_frame: u8,
    /// AV1 loop-restoration parameters.
    pub loop_restoration: Av1LoopRestoration,
    /// Per-reference AV1 global-motion parameters.
    pub global_motion: Av1GlobalMotion,
    /// Bitmask of `av1_frame_flag` values.
    pub flags: u32,
    /// AV1 frame type.
    pub frame_type: Av1FrameType,
    /// Frame order hint.
    pub order_hint: u32,
    /// Upscaled frame width in pixels.
    pub upscaled_width: u32,
    /// Interpolation filter selected for the frame.
    pub interpolation_filter: Av1InterpolationFilter,
    /// Transform mode selected for the frame.
    pub tx_mode: Av1TxMode,
    /// Coded frame width in pixels minus one.
    pub frame_width_minus_1: u32,
    /// Coded frame height in pixels minus one.
    pub frame_height_minus_1: u32,
    /// Render width in pixels minus one.
    pub render_width_minus_1: u16,
    /// Render height in pixels minus one.
    pub render_height_minus_1: u16,
    /// Current frame identifier.
    pub current_frame_id: u32,
    /// Per-operating-point buffer removal times.
    pub buffer_removal_time: [u32; av1::MAX_OPERATING_POINTS],
    /// Reserved padding; callers must zero it.
    pub reserved: [u8; 4],
    /// Order hints for each reference slot.
    pub order_hints: [u32; av1::TOTAL_REFS_PER_FRAME],
    /// Capture-buffer timestamps in nanoseconds for reference slots.
    pub reference_frame_ts: [u64; av1::TOTAL_REFS_PER_FRAME],
    /// Reference slot indices; -1 marks an unused inter reference.
    pub ref_frame_idx: [i8; av1::REFS_PER_FRAME],
    /// Bitmask of reference slots refreshed by the frame.
    pub refresh_frame_flags: u8,
}

/// `V4L2_AV1_FILM_GRAIN_FLAG_*`。
pub mod av1_film_grain_flag {
    /// Applies film grain during reconstruction.
    pub const APPLY_GRAIN: u8 = 0x1;
    /// Updates film-grain parameters for the frame.
    pub const UPDATE_GRAIN: u8 = 0x2;
    /// Derives chroma scaling from luma scaling.
    pub const CHROMA_SCALING_FROM_LUMA: u8 = 0x4;
    /// Enables overlapping film-grain blocks.
    pub const OVERLAP: u8 = 0x8;
    /// Clips synthesized grain to the restricted range.
    pub const CLIP_TO_RESTRICTED_RANGE: u8 = 0x10;
}

/// `struct v4l2_ctrl_av1_film_grain` —— AV1 胶片颗粒参数。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CtrlAv1FilmGrain {
    /// Bitmask of `av1_film_grain_flag` values.
    pub flags: u8,
    /// Cr multiplier used in film-grain synthesis.
    pub cr_mult: u8,
    /// Random seed used for film-grain synthesis.
    pub grain_seed: u16,
    /// Reference slot whose film-grain parameters are reused.
    pub film_grain_params_ref_idx: u8,
    /// Number of luma film-grain scaling points.
    pub num_y_points: u8,
    /// Luma input values for the scaling points.
    pub point_y_value: [u8; av1::MAX_NUM_Y_POINTS],
    /// Luma scaling factors for the scaling points.
    pub point_y_scaling: [u8; av1::MAX_NUM_Y_POINTS],
    /// Number of Cb film-grain scaling points.
    pub num_cb_points: u8,
    /// Cb input values for the scaling points.
    pub point_cb_value: [u8; av1::MAX_NUM_CB_POINTS],
    /// Cb scaling factors for the scaling points.
    pub point_cb_scaling: [u8; av1::MAX_NUM_CB_POINTS],
    /// Number of Cr film-grain scaling points.
    pub num_cr_points: u8,
    /// Cr input values for the scaling points.
    pub point_cr_value: [u8; av1::MAX_NUM_CR_POINTS],
    /// Cr scaling factors for the scaling points.
    pub point_cr_scaling: [u8; av1::MAX_NUM_CR_POINTS],
    /// Film-grain scaling exponent minus eight.
    pub grain_scaling_minus_8: u8,
    /// Autoregressive coefficient lag.
    pub ar_coeff_lag: u8,
    /// Luma autoregressive coefficients stored with +128 bias.
    pub ar_coeffs_y_plus_128: [u8; av1::AR_COEFFS_SIZE],
    /// Cb autoregressive coefficients stored with +128 bias.
    pub ar_coeffs_cb_plus_128: [u8; av1::AR_COEFFS_SIZE],
    /// Cr autoregressive coefficients stored with +128 bias.
    pub ar_coeffs_cr_plus_128: [u8; av1::AR_COEFFS_SIZE],
    /// Autoregressive coefficient shift minus six.
    pub ar_coeff_shift_minus_6: u8,
    /// Shift applied to generated grain samples.
    pub grain_scale_shift: u8,
    /// Cb multiplier used in film-grain synthesis.
    pub cb_mult: u8,
    /// Cb luma multiplier used in film-grain synthesis.
    pub cb_luma_mult: u8,
    /// Cr luma multiplier used in film-grain synthesis.
    pub cr_luma_mult: u8,
    /// Cb offset applied during film-grain synthesis.
    pub cb_offset: u16,
    /// Cr offset applied during film-grain synthesis.
    pub cr_offset: u16,
    /// Reserved padding; callers must zero it.
    pub reserved: [u8; 4],
}

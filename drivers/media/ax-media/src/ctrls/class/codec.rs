//! 有状态编解码控件。

use super::CtrlClass;

/// `V4L2_CTRL_CLASS_CODEC` —— 有状态编解码控件。
pub const CLASS_ID: u32 = CtrlClass::Codec as u32;

/// `V4L2_CID_CODEC_CLASS = (V4L2_CTRL_CLASS_CODEC | 1)`。
pub const CID_CLASS: u32 = CLASS_ID | 1;

/// `V4L2_CID_CODEC_BASE = (V4L2_CTRL_CLASS_CODEC | 0x900) = 0x00990900`。
pub const CID_BASE: u32 = CLASS_ID | 0x900;

/// `V4L2_CID_CODEC_CX2341X_BASE = (V4L2_CTRL_CLASS_CODEC | 0x1000) = 0x00991000`。
pub const CX2341X_CID_BASE: u32 = CLASS_ID | 0x1000;

/// `V4L2_CID_CODEC_MFC51_BASE = (V4L2_CTRL_CLASS_CODEC | 0x1100) = 0x00991100`。
pub const MFC51_CID_BASE: u32 = CLASS_ID | 0x1100;

// ── 菜单枚举 ─────────────────────────────────────────────────

/// `enum v4l2_mpeg_stream_type` —— `V4L2_CID_MPEG_STREAM_TYPE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegStreamType {
    /// Selects MPEG-2 Program Stream container output.
    Mpeg2Ps   = 0,
    /// Selects MPEG-2 Transport Stream container output.
    Mpeg2Ts   = 1,
    /// Selects MPEG-1 System Stream container output.
    Mpeg1Ss   = 2,
    /// Selects MPEG-2 output with DVD-Video constraints.
    Mpeg2Dvd  = 3,
    /// Selects MPEG-1 output with Video CD constraints.
    Mpeg1Vcd  = 4,
    /// Selects MPEG-2 output with Super Video CD constraints.
    Mpeg2Svcd = 5,
}

/// `enum v4l2_mpeg_stream_vbi_fmt` —— `V4L2_CID_MPEG_STREAM_VBI_FMT` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegStreamVbiFmt {
    /// Disables vertical blanking interval data in the MPEG stream.
    None = 0,
    /// Embeds vertical blanking interval data in ivtv format.
    Ivtv = 1,
}

/// `enum v4l2_mpeg_audio_sampling_freq` —— `V4L2_CID_MPEG_AUDIO_SAMPLING_FREQ` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegAudioSamplingFreq {
    /// Selects a 44.1 kHz MPEG audio sampling rate.
    Hz44100 = 0,
    /// Selects a 48 kHz MPEG audio sampling rate.
    Hz48000 = 1,
    /// Selects a 32 kHz MPEG audio sampling rate.
    Hz32000 = 2,
}

/// `enum v4l2_mpeg_audio_encoding` —— `V4L2_CID_MPEG_AUDIO_ENCODING` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegAudioEncoding {
    /// Selects MPEG-1 Audio Layer I encoding.
    Layer1 = 0,
    /// Selects MPEG-1 Audio Layer II encoding.
    Layer2 = 1,
    /// Selects MPEG-1 Audio Layer III (MP3) encoding.
    Layer3 = 2,
    /// Selects Advanced Audio Coding (AAC).
    Aac    = 3,
    /// Selects Dolby Digital (AC-3) audio.
    Ac3    = 4,
}

/// `enum v4l2_mpeg_audio_l1_bitrate` —— `V4L2_CID_MPEG_AUDIO_L1_BITRATE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegAudioL1Bitrate {
    /// Selects a 32 kbps MPEG-1 Audio Layer I bitrate.
    Kbps32  = 0,
    /// Selects a 64 kbps MPEG-1 Audio Layer I bitrate.
    Kbps64  = 1,
    /// Selects a 96 kbps MPEG-1 Audio Layer I bitrate.
    Kbps96  = 2,
    /// Selects a 128 kbps MPEG-1 Audio Layer I bitrate.
    Kbps128 = 3,
    /// Selects a 160 kbps MPEG-1 Audio Layer I bitrate.
    Kbps160 = 4,
    /// Selects a 192 kbps MPEG-1 Audio Layer I bitrate.
    Kbps192 = 5,
    /// Selects a 224 kbps MPEG-1 Audio Layer I bitrate.
    Kbps224 = 6,
    /// Selects a 256 kbps MPEG-1 Audio Layer I bitrate.
    Kbps256 = 7,
    /// Selects a 288 kbps MPEG-1 Audio Layer I bitrate.
    Kbps288 = 8,
    /// Selects a 320 kbps MPEG-1 Audio Layer I bitrate.
    Kbps320 = 9,
    /// Selects a 352 kbps MPEG-1 Audio Layer I bitrate.
    Kbps352 = 10,
    /// Selects a 384 kbps MPEG-1 Audio Layer I bitrate.
    Kbps384 = 11,
    /// Selects a 416 kbps MPEG-1 Audio Layer I bitrate.
    Kbps416 = 12,
    /// Selects a 448 kbps MPEG-1 Audio Layer I bitrate.
    Kbps448 = 13,
}

/// `enum v4l2_mpeg_audio_l2_bitrate` —— `V4L2_CID_MPEG_AUDIO_L2_BITRATE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegAudioL2Bitrate {
    /// Selects a 32 kbps MPEG-1 Audio Layer II bitrate.
    Kbps32  = 0,
    /// Selects a 48 kbps MPEG-1 Audio Layer II bitrate.
    Kbps48  = 1,
    /// Selects a 56 kbps MPEG-1 Audio Layer II bitrate.
    Kbps56  = 2,
    /// Selects a 64 kbps MPEG-1 Audio Layer II bitrate.
    Kbps64  = 3,
    /// Selects a 80 kbps MPEG-1 Audio Layer II bitrate.
    Kbps80  = 4,
    /// Selects a 96 kbps MPEG-1 Audio Layer II bitrate.
    Kbps96  = 5,
    /// Selects a 112 kbps MPEG-1 Audio Layer II bitrate.
    Kbps112 = 6,
    /// Selects a 128 kbps MPEG-1 Audio Layer II bitrate.
    Kbps128 = 7,
    /// Selects a 160 kbps MPEG-1 Audio Layer II bitrate.
    Kbps160 = 8,
    /// Selects a 192 kbps MPEG-1 Audio Layer II bitrate.
    Kbps192 = 9,
    /// Selects a 224 kbps MPEG-1 Audio Layer II bitrate.
    Kbps224 = 10,
    /// Selects a 256 kbps MPEG-1 Audio Layer II bitrate.
    Kbps256 = 11,
    /// Selects a 320 kbps MPEG-1 Audio Layer II bitrate.
    Kbps320 = 12,
    /// Selects a 384 kbps MPEG-1 Audio Layer II bitrate.
    Kbps384 = 13,
}

/// `enum v4l2_mpeg_audio_l3_bitrate` —— `V4L2_CID_MPEG_AUDIO_L3_BITRATE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegAudioL3Bitrate {
    /// Selects a 32 kbps MPEG-1 Audio Layer III bitrate.
    Kbps32  = 0,
    /// Selects a 40 kbps MPEG-1 Audio Layer III bitrate.
    Kbps40  = 1,
    /// Selects a 48 kbps MPEG-1 Audio Layer III bitrate.
    Kbps48  = 2,
    /// Selects a 56 kbps MPEG-1 Audio Layer III bitrate.
    Kbps56  = 3,
    /// Selects a 64 kbps MPEG-1 Audio Layer III bitrate.
    Kbps64  = 4,
    /// Selects a 80 kbps MPEG-1 Audio Layer III bitrate.
    Kbps80  = 5,
    /// Selects a 96 kbps MPEG-1 Audio Layer III bitrate.
    Kbps96  = 6,
    /// Selects a 112 kbps MPEG-1 Audio Layer III bitrate.
    Kbps112 = 7,
    /// Selects a 128 kbps MPEG-1 Audio Layer III bitrate.
    Kbps128 = 8,
    /// Selects a 160 kbps MPEG-1 Audio Layer III bitrate.
    Kbps160 = 9,
    /// Selects a 192 kbps MPEG-1 Audio Layer III bitrate.
    Kbps192 = 10,
    /// Selects a 224 kbps MPEG-1 Audio Layer III bitrate.
    Kbps224 = 11,
    /// Selects a 256 kbps MPEG-1 Audio Layer III bitrate.
    Kbps256 = 12,
    /// Selects a 320 kbps MPEG-1 Audio Layer III bitrate.
    Kbps320 = 13,
}

/// `enum v4l2_mpeg_audio_mode` —— `V4L2_CID_MPEG_AUDIO_MODE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegAudioMode {
    /// Encodes two independent stereo channels.
    Stereo      = 0,
    /// Encodes stereo using joint intensity and MS coding.
    JointStereo = 1,
    /// Encodes two independent mono channels.
    Dual        = 2,
    /// Encodes a single mono channel.
    Mono        = 3,
}

/// `enum v4l2_mpeg_audio_mode_extension` —— `V4L2_CID_MPEG_AUDIO_MODE_EXTENSION` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegAudioModeExtension {
    /// Sets the intensity-stereo mode-extension bound to 4 kHz.
    Bound4  = 0,
    /// Sets the intensity-stereo mode-extension bound to 8 kHz.
    Bound8  = 1,
    /// Sets the intensity-stereo mode-extension bound to 12 kHz.
    Bound12 = 2,
    /// Sets the intensity-stereo mode-extension bound to 16 kHz.
    Bound16 = 3,
}

/// `enum v4l2_mpeg_audio_emphasis` —— `V4L2_CID_MPEG_AUDIO_EMPHASIS` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegAudioEmphasis {
    /// Disables audio pre-emphasis.
    None     = 0,
    /// Applies 50/15-microsecond audio pre-emphasis.
    Div50Us  = 1,
    /// Applies CCITT J.17 audio pre-emphasis.
    CcittJ17 = 2,
}

/// `enum v4l2_mpeg_audio_crc` —— `V4L2_CID_MPEG_AUDIO_CRC` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegAudioCrc {
    /// Disables MPEG audio CRC protection.
    None  = 0,
    /// Enables the 16-bit MPEG audio CRC.
    Crc16 = 1,
}

/// `enum v4l2_mpeg_audio_ac3_bitrate` —— `V4L2_CID_MPEG_AUDIO_AC3_BITRATE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegAudioAc3Bitrate {
    /// Selects a 32 kbps AC-3 audio bitrate.
    Kbps32  = 0,
    /// Selects a 40 kbps AC-3 audio bitrate.
    Kbps40  = 1,
    /// Selects a 48 kbps AC-3 audio bitrate.
    Kbps48  = 2,
    /// Selects a 56 kbps AC-3 audio bitrate.
    Kbps56  = 3,
    /// Selects a 64 kbps AC-3 audio bitrate.
    Kbps64  = 4,
    /// Selects a 80 kbps AC-3 audio bitrate.
    Kbps80  = 5,
    /// Selects a 96 kbps AC-3 audio bitrate.
    Kbps96  = 6,
    /// Selects a 112 kbps AC-3 audio bitrate.
    Kbps112 = 7,
    /// Selects a 128 kbps AC-3 audio bitrate.
    Kbps128 = 8,
    /// Selects a 160 kbps AC-3 audio bitrate.
    Kbps160 = 9,
    /// Selects a 192 kbps AC-3 audio bitrate.
    Kbps192 = 10,
    /// Selects a 224 kbps AC-3 audio bitrate.
    Kbps224 = 11,
    /// Selects a 256 kbps AC-3 audio bitrate.
    Kbps256 = 12,
    /// Selects a 320 kbps AC-3 audio bitrate.
    Kbps320 = 13,
    /// Selects a 384 kbps AC-3 audio bitrate.
    Kbps384 = 14,
    /// Selects a 448 kbps AC-3 audio bitrate.
    Kbps448 = 15,
    /// Selects a 512 kbps AC-3 audio bitrate.
    Kbps512 = 16,
    /// Selects a 576 kbps AC-3 audio bitrate.
    Kbps576 = 17,
    /// Selects a 640 kbps AC-3 audio bitrate.
    Kbps640 = 18,
}

/// `enum v4l2_mpeg_audio_dec_playback` —— `V4L2_CID_MPEG_AUDIO_DEC_PLAYBACK` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegAudioDecPlayback {
    /// Lets the decoder select the playback channel routing.
    Auto          = 0,
    /// Routes decoded audio to stereo playback.
    Stereo        = 1,
    /// Routes the selected audio stream to the left channel.
    Left          = 2,
    /// Routes the selected audio stream to the right channel.
    Right         = 3,
    /// Routes decoded audio to a mono playback channel.
    Mono          = 4,
    /// Swaps the left and right stereo channels during playback.
    SwappedStereo = 5,
}

/// `enum v4l2_mpeg_video_encoding` —— `V4L2_CID_MPEG_VIDEO_ENCODING` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoEncoding {
    /// Selects MPEG-1 video encoding.
    Mpeg1    = 0,
    /// Selects MPEG-2 video encoding.
    Mpeg2    = 1,
    /// Selects MPEG-4 AVC (H.264) video encoding.
    Mpeg4Avc = 2,
}

/// `enum v4l2_mpeg_video_aspect` —— `V4L2_CID_MPEG_VIDEO_ASPECT` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoAspect {
    /// Signals a square 1:1 pixel aspect ratio.
    Aspect1x1     = 0,
    /// Signals a 4:3 display aspect ratio.
    Aspect4x3     = 1,
    /// Signals a 16:9 display aspect ratio.
    Aspect16x9    = 2,
    /// Signals a 2.21:1 display aspect ratio.
    Aspect221x100 = 3,
}

/// `enum v4l2_mpeg_video_bitrate_mode` —— `V4L2_CID_MPEG_VIDEO_BITRATE_MODE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoBitrateMode {
    /// Uses variable-bitrate encoding.
    Vbr = 0,
    /// Uses constant-bitrate encoding.
    Cbr = 1,
    /// Uses constant-quality rate control.
    Cq  = 2,
}

/// `enum v4l2_mpeg_video_header_mode` —— `V4L2_CID_MPEG_VIDEO_HEADER_MODE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoHeaderMode {
    /// Emits sequence headers in a separate capture buffer.
    Separate           = 0,
    /// Prepends sequence headers to the first coded frame.
    JoinedWith1stFrame = 1,
}

/// `enum v4l2_mpeg_video_multi_slice_mode` —— `V4L2_CID_MPEG_VIDEO_MULTI_SLICE_MODE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoMultiSliceMode {
    /// Emits one slice per frame.
    Single   = 0,
    /// Splits slices according to a maximum macroblock count.
    MaxMb    = 1,
    /// Splits slices according to a maximum encoded byte count.
    MaxBytes = 2,
}

/// `enum v4l2_mpeg_video_intra_refresh_period_type` —— `V4L2_CID_MPEG_VIDEO_INTRA_REFRESH_PERIOD_TYPE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoIntraRefreshPeriodType {
    /// Schedules intra refresh positions pseudorandomly.
    Random = 0,
    /// Schedules intra refresh positions cyclically.
    Cyclic = 1,
}

/// `enum v4l2_mpeg_video_mpeg2_level` —— `V4L2_CID_MPEG_VIDEO_MPEG2_LEVEL` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoMpeg2Level {
    /// Selects MPEG-2 Low level.
    Low      = 0,
    /// Selects MPEG-2 Main level.
    Main     = 1,
    /// Selects MPEG-2 High 1440 level.
    High1440 = 2,
    /// Selects MPEG-2 High level.
    High     = 3,
}

/// `enum v4l2_mpeg_video_mpeg2_profile` —— `V4L2_CID_MPEG_VIDEO_MPEG2_PROFILE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoMpeg2Profile {
    /// Selects the MPEG-2 Simple profile.
    Simple            = 0,
    /// Selects the MPEG-2 Main profile.
    Main              = 1,
    /// Selects the MPEG-2 SNR Scalable profile.
    SnrScalable       = 2,
    /// Selects the MPEG-2 Spatially Scalable profile.
    SpatiallyScalable = 3,
    /// Selects the MPEG-2 High profile.
    High              = 4,
    /// Selects the MPEG-2 Multiview profile.
    Multiview         = 5,
}

/// `enum v4l2_mpeg_video_h264_entropy_mode` —— `V4L2_CID_MPEG_VIDEO_H264_ENTROPY_MODE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoH264EntropyMode {
    /// Selects Context-Adaptive Variable-Length Coding (CAVLC).
    Cavlc = 0,
    /// Selects Context-Adaptive Binary Arithmetic Coding (CABAC).
    Cabac = 1,
}

/// `enum v4l2_mpeg_video_h264_level` —— `V4L2_CID_MPEG_VIDEO_H264_LEVEL` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoH264Level {
    /// Selects H.264 Level 1.0.
    Level1_0 = 0,
    /// Selects H.264 Level 1b.
    Level1B  = 1,
    /// Selects H.264 Level 1.1.
    Level1_1 = 2,
    /// Selects H.264 Level 1.2.
    Level1_2 = 3,
    /// Selects H.264 Level 1.3.
    Level1_3 = 4,
    /// Selects H.264 Level 2.0.
    Level2_0 = 5,
    /// Selects H.264 Level 2.1.
    Level2_1 = 6,
    /// Selects H.264 Level 2.2.
    Level2_2 = 7,
    /// Selects H.264 Level 3.0.
    Level3_0 = 8,
    /// Selects H.264 Level 3.1.
    Level3_1 = 9,
    /// Selects H.264 Level 3.2.
    Level3_2 = 10,
    /// Selects H.264 Level 4.0.
    Level4_0 = 11,
    /// Selects H.264 Level 4.1.
    Level4_1 = 12,
    /// Selects H.264 Level 4.2.
    Level4_2 = 13,
    /// Selects H.264 Level 5.0.
    Level5_0 = 14,
    /// Selects H.264 Level 5.1.
    Level5_1 = 15,
    /// Selects H.264 Level 5.2.
    Level5_2 = 16,
    /// Selects H.264 Level 6.0.
    Level6_0 = 17,
    /// Selects H.264 Level 6.1.
    Level6_1 = 18,
    /// Selects H.264 Level 6.2.
    Level6_2 = 19,
}

/// `enum v4l2_mpeg_video_h264_loop_filter_mode` —— `V4L2_CID_MPEG_VIDEO_H264_LOOP_FILTER_MODE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoH264LoopFilterMode {
    /// Enables the H.264 deblocking filter.
    Enabled  = 0,
    /// Disables the H.264 deblocking filter.
    Disabled = 1,
    /// Disables deblocking across slice boundaries.
    DisabledAtSliceBoundary = 2,
}

/// `enum v4l2_mpeg_video_h264_profile` —— `V4L2_CID_MPEG_VIDEO_H264_PROFILE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoH264Profile {
    /// Selects the H.264 Baseline profile.
    Baseline            = 0,
    /// Selects the H.264 Constrained Baseline profile.
    ConstrainedBaseline = 1,
    /// Selects the H.264 Main profile.
    Main                = 2,
    /// Selects the H.264 Extended profile.
    Extended            = 3,
    /// Selects the H.264 High profile.
    High                = 4,
    /// Selects the H.264 High 10 profile.
    High10              = 5,
    /// Selects the H.264 High 4:2:2 profile.
    High422             = 6,
    /// Selects the H.264 High 4:4:4 Predictive profile.
    High444Predictive   = 7,
    /// Selects the H.264 High 10 Intra profile.
    High10Intra         = 8,
    /// Selects the H.264 High 4:2:2 Intra profile.
    High422Intra        = 9,
    /// Selects the H.264 High 4:4:4 Intra profile.
    High444Intra        = 10,
    /// Selects the H.264 CAVLC 4:4:4 Intra profile.
    Cavlc444Intra       = 11,
    /// Selects the H.264 Scalable Baseline profile.
    ScalableBaseline    = 12,
    /// Selects the H.264 Scalable High profile.
    ScalableHigh        = 13,
    /// Selects the H.264 Scalable High Intra profile.
    ScalableHighIntra   = 14,
    /// Selects the H.264 Stereo High profile.
    StereoHigh          = 15,
    /// Selects the H.264 Multiview High profile.
    MultiviewHigh       = 16,
    /// Selects the H.264 Constrained High profile.
    ConstrainedHigh     = 17,
}

/// `enum v4l2_mpeg_video_h264_vui_sar_idc` —— `V4L2_CID_MPEG_VIDEO_H264_VUI_SAR_IDC` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoH264VuiSarIdc {
    /// Leaves the H.264 VUI sample aspect ratio unspecified.
    Unspecified = 0,
    /// Declares a 1:1 sample aspect ratio.
    Idc1x1      = 1,
    /// Declares a 12:11 sample aspect ratio.
    Idc12x11    = 2,
    /// Declares a 10:11 sample aspect ratio.
    Idc10x11    = 3,
    /// Declares a 16:11 sample aspect ratio.
    Idc16x11    = 4,
    /// Declares a 40:33 sample aspect ratio.
    Idc40x33    = 5,
    /// Declares a 24:11 sample aspect ratio.
    Idc24x11    = 6,
    /// Declares a 20:11 sample aspect ratio.
    Idc20x11    = 7,
    /// Declares a 32:11 sample aspect ratio.
    Idc32x11    = 8,
    /// Declares an 80:33 sample aspect ratio.
    Idc80x33    = 9,
    /// Declares an 18:11 sample aspect ratio.
    Idc18x11    = 10,
    /// Declares a 15:11 sample aspect ratio.
    Idc15x11    = 11,
    /// Declares a 64:33 sample aspect ratio.
    Idc64x33    = 12,
    /// Declares a 160:99 sample aspect ratio.
    Idc160x99   = 13,
    /// Declares a 4:3 sample aspect ratio.
    Idc4x3      = 14,
    /// Declares a 3:2 sample aspect ratio.
    Idc3x2      = 15,
    /// Declares a 2:1 sample aspect ratio.
    Idc2x1      = 16,
    /// Uses explicit extended sample-aspect-ratio dimensions.
    Extended    = 17,
}

/// `enum v4l2_mpeg_video_h264_sei_fp_arrangement_type` —— `V4L2_CID_MPEG_VIDEO_H264_SEI_FP_ARRANGEMENT_TYPE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoH264SeiFpArrangementType {
    /// Arranges frame-packed views in a checkerboard pattern.
    Checkerboard = 0,
    /// Arranges frame-packed views in interleaved columns.
    Column       = 1,
    /// Arranges frame-packed views in interleaved rows.
    Row          = 2,
    /// Arranges frame-packed views side by side.
    SideBySide   = 3,
    /// Arranges frame-packed views top to bottom.
    TopBottom    = 4,
    /// Marks the frame-packed views as temporally interleaved.
    Temporal     = 5,
}

/// `enum v4l2_mpeg_video_h264_fmo_map_type` —— `V4L2_CID_MPEG_VIDEO_H264_FMO_MAP_TYPE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoH264FmoMapType {
    /// Maps flexible macroblock groups as interleaved slices.
    InterleavedSlices = 0,
    /// Maps flexible macroblock groups as scattered slices.
    ScatteredSlices   = 1,
    /// Uses foreground and left-over slice groups.
    ForegroundWithLeftOver = 2,
    /// Uses a rectangular box-out slice-group map.
    BoxOut            = 3,
    /// Builds the slice-group map in raster-scan order.
    RasterScan        = 4,
    /// Builds the slice-group map in wipe-scan order.
    WipeScan          = 5,
    /// Uses an explicitly supplied slice-group map.
    Explicit          = 6,
}

/// `enum v4l2_mpeg_video_h264_fmo_change_dir` —— `V4L2_CID_MPEG_VIDEO_H264_FMO_CHANGE_DIRECTION` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoH264FmoChangeDir {
    /// Changes slice-group positions toward the right.
    Right = 0,
    /// Changes slice-group positions toward the left.
    Left  = 1,
}

/// `enum v4l2_mpeg_video_h264_hierarchical_coding_type` —— `V4L2_CID_MPEG_VIDEO_H264_HIERARCHICAL_CODING_TYPE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoH264HierarchicalCodingType {
    /// Uses B frames for H.264 hierarchical prediction layers.
    HierCodingB = 0,
    /// Uses P frames for H.264 hierarchical prediction layers.
    HierCodingP = 1,
}

/// `enum v4l2_mpeg_video_mpeg4_level` —— `V4L2_CID_MPEG_VIDEO_MPEG4_LEVEL` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoMpeg4Level {
    /// Selects MPEG-4 Level 0.
    Level0  = 0,
    /// Selects MPEG-4 Level 0b.
    Level0B = 1,
    /// Selects MPEG-4 Level 1.
    Level1  = 2,
    /// Selects MPEG-4 Level 2.
    Level2  = 3,
    /// Selects MPEG-4 Level 3.
    Level3  = 4,
    /// Selects MPEG-4 Level 3b.
    Level3B = 5,
    /// Selects MPEG-4 Level 4.
    Level4  = 6,
    /// Selects MPEG-4 Level 5.
    Level5  = 7,
}

/// `enum v4l2_mpeg_video_mpeg4_profile` —— `V4L2_CID_MPEG_VIDEO_MPEG4_PROFILE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoMpeg4Profile {
    /// Selects the MPEG-4 Simple profile.
    Simple         = 0,
    /// Selects the MPEG-4 Advanced Simple profile.
    AdvancedSimple = 1,
    /// Selects the MPEG-4 Core profile.
    Core           = 2,
    /// Selects the MPEG-4 Simple Scalable profile.
    SimpleScalable = 3,
    /// Selects the MPEG-4 Advanced Coding Efficiency profile.
    AdvancedCodingEfficiency = 4,
}

/// `enum v4l2_vp8_num_partitions` —— `V4L2_CID_MPEG_VIDEO_VPX_NUM_PARTITIONS` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vp8NumPartitions {
    /// Uses one token partition for VP8 encoding.
    Partitions1 = 0,
    /// Uses two token partitions for VP8 encoding.
    Partitions2 = 1,
    /// Uses four token partitions for VP8 encoding.
    Partitions4 = 2,
    /// Uses eight token partitions for VP8 encoding.
    Partitions8 = 3,
}

/// `enum v4l2_vp8_num_ref_frames` —— `V4L2_CID_MPEG_VIDEO_VPX_NUM_REF_FRAMES` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vp8NumRefFrames {
    /// Keeps one reference frame for VP8 encoding.
    RefFrame1 = 0,
    /// Keeps two reference frames for VP8 encoding.
    RefFrame2 = 1,
    /// Keeps three reference frames for VP8 encoding.
    RefFrame3 = 2,
}

/// `enum v4l2_vp8_golden_frame_sel` —— `V4L2_CID_MPEG_VIDEO_VPX_GOLDEN_FRAME_SEL` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vp8GoldenFrameSel {
    /// Reuses the previous VP8 golden-frame selection.
    UsePrev      = 0,
    /// Updates the VP8 golden frame at the configured period.
    UseRefPeriod = 1,
}

/// `enum v4l2_mpeg_video_vp8_profile` —— `V4L2_CID_MPEG_VIDEO_VP8_PROFILE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoVp8Profile {
    /// Selects VP8 profile 0.
    Profile0 = 0,
    /// Selects VP8 profile 1.
    Profile1 = 1,
    /// Selects VP8 profile 2.
    Profile2 = 2,
    /// Selects VP8 profile 3.
    Profile3 = 3,
}

/// `enum v4l2_mpeg_video_vp9_profile` —— `V4L2_CID_MPEG_VIDEO_VP9_PROFILE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoVp9Profile {
    /// Selects VP9 profile 0 (8-bit 4:2:0).
    Profile0 = 0,
    /// Selects VP9 profile 1 (8-bit 4:2:2 or 4:4:4).
    Profile1 = 1,
    /// Selects VP9 profile 2 (10/12-bit 4:2:0).
    Profile2 = 2,
    /// Selects VP9 profile 3 (10/12-bit 4:2:2 or 4:4:4).
    Profile3 = 3,
}

/// `enum v4l2_mpeg_video_vp9_level` —— `V4L2_CID_MPEG_VIDEO_VP9_LEVEL` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoVp9Level {
    /// Selects VP9 Level 1.0.
    Level1_0 = 0,
    /// Selects VP9 Level 1.1.
    Level1_1 = 1,
    /// Selects VP9 Level 2.0.
    Level2_0 = 2,
    /// Selects VP9 Level 2.1.
    Level2_1 = 3,
    /// Selects VP9 Level 3.0.
    Level3_0 = 4,
    /// Selects VP9 Level 3.1.
    Level3_1 = 5,
    /// Selects VP9 Level 4.0.
    Level4_0 = 6,
    /// Selects VP9 Level 4.1.
    Level4_1 = 7,
    /// Selects VP9 Level 5.0.
    Level5_0 = 8,
    /// Selects VP9 Level 5.1.
    Level5_1 = 9,
    /// Selects VP9 Level 5.2.
    Level5_2 = 10,
    /// Selects VP9 Level 6.0.
    Level6_0 = 11,
    /// Selects VP9 Level 6.1.
    Level6_1 = 12,
    /// Selects VP9 Level 6.2.
    Level6_2 = 13,
}

/// `enum v4l2_mpeg_video_hevc_profile` —— `V4L2_CID_MPEG_VIDEO_HEVC_PROFILE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoHevcProfile {
    /// Selects the HEVC Main profile.
    Main             = 0,
    /// Selects the HEVC Main Still Picture profile.
    MainStillPicture = 1,
    /// Selects the HEVC Main 10 profile.
    Main10           = 2,
}

/// `enum v4l2_mpeg_video_hevc_level` —— `V4L2_CID_MPEG_VIDEO_HEVC_LEVEL` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoHevcLevel {
    /// Selects HEVC Level 1.
    Level1   = 0,
    /// Selects HEVC Level 2.
    Level2   = 1,
    /// Selects HEVC Level 2.1.
    Level2_1 = 2,
    /// Selects HEVC Level 3.
    Level3   = 3,
    /// Selects HEVC Level 3.1.
    Level3_1 = 4,
    /// Selects HEVC Level 4.
    Level4   = 5,
    /// Selects HEVC Level 4.1.
    Level4_1 = 6,
    /// Selects HEVC Level 5.
    Level5   = 7,
    /// Selects HEVC Level 5.1.
    Level5_1 = 8,
    /// Selects HEVC Level 5.2.
    Level5_2 = 9,
    /// Selects HEVC Level 6.
    Level6   = 10,
    /// Selects HEVC Level 6.1.
    Level6_1 = 11,
    /// Selects HEVC Level 6.2.
    Level6_2 = 12,
}

/// `enum v4l2_mpeg_video_hevc_tier` —— `V4L2_CID_MPEG_VIDEO_HEVC_TIER` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoHevcTier {
    /// Selects the HEVC Main tier.
    Main = 0,
    /// Selects the HEVC High tier.
    High = 1,
}

/// `enum v4l2_cid_mpeg_video_hevc_loop_filter_mode` —— `V4L2_CID_MPEG_VIDEO_HEVC_LOOP_FILTER_MODE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoHevcLoopFilterMode {
    /// Disables the HEVC deblocking filter.
    Disabled = 0,
    /// Enables the HEVC deblocking filter.
    Enabled  = 1,
    /// Disables HEVC deblocking across slice boundaries.
    DisabledAtSliceBoundary = 2,
}

/// `enum v4l2_cid_mpeg_video_hevc_refresh_type` —— `V4L2_CID_MPEG_VIDEO_HEVC_REFRESH_TYPE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoHevcRefreshType {
    /// Does not force an HEVC refresh picture type.
    None = 0,
    /// Uses a Clean Random Access (CRA) picture for refresh.
    Cra  = 1,
    /// Uses an Instantaneous Decoder Refresh (IDR) picture.
    Idr  = 2,
}

/// `enum v4l2_cid_mpeg_video_hevc_size_of_length_field` —— `V4L2_CID_MPEG_VIDEO_HEVC_SIZE_OF_LENGTH_FIELD` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoHevcSizeOfLengthField {
    /// Selects a zero-byte HEVC NAL-unit length field.
    Size0 = 0,
    /// Selects a one-byte HEVC NAL-unit length field.
    Size1 = 1,
    /// Selects a two-byte HEVC NAL-unit length field.
    Size2 = 2,
    /// Selects a four-byte HEVC NAL-unit length field.
    Size4 = 3,
}

/// `enum v4l2_mpeg_video_frame_skip_mode` —— `V4L2_CID_MPEG_VIDEO_FRAME_SKIP_MODE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoFrameSkipMode {
    /// Disables encoder frame skipping.
    Disabled   = 0,
    /// Skips frames when the configured bitrate level is exceeded.
    LevelLimit = 1,
    /// Skips frames when the output buffer fills.
    BufLimit   = 2,
}

/// `enum v4l2_mpeg_video_av1_profile` —— `V4L2_CID_MPEG_VIDEO_AV1_PROFILE` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoAv1Profile {
    /// Selects the AV1 Main profile.
    Main         = 0,
    /// Selects the AV1 High profile.
    High         = 1,
    /// Selects the AV1 Professional profile.
    Professional = 2,
}

/// `enum v4l2_mpeg_video_av1_level` —— `V4L2_CID_MPEG_VIDEO_AV1_LEVEL` 菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegVideoAv1Level {
    /// Selects AV1 Level 2.0.
    Level2_0 = 0,
    /// Selects AV1 Level 2.1.
    Level2_1 = 1,
    /// Selects AV1 Level 2.2.
    Level2_2 = 2,
    /// Selects AV1 Level 2.3.
    Level2_3 = 3,
    /// Selects AV1 Level 3.0.
    Level3_0 = 4,
    /// Selects AV1 Level 3.1.
    Level3_1 = 5,
    /// Selects AV1 Level 3.2.
    Level3_2 = 6,
    /// Selects AV1 Level 3.3.
    Level3_3 = 7,
    /// Selects AV1 Level 4.0.
    Level4_0 = 8,
    /// Selects AV1 Level 4.1.
    Level4_1 = 9,
    /// Selects AV1 Level 4.2.
    Level4_2 = 10,
    /// Selects AV1 Level 4.3.
    Level4_3 = 11,
    /// Selects AV1 Level 5.0.
    Level5_0 = 12,
    /// Selects AV1 Level 5.1.
    Level5_1 = 13,
    /// Selects AV1 Level 5.2.
    Level5_2 = 14,
    /// Selects AV1 Level 5.3.
    Level5_3 = 15,
    /// Selects AV1 Level 6.0.
    Level6_0 = 16,
    /// Selects AV1 Level 6.1.
    Level6_1 = 17,
    /// Selects AV1 Level 6.2.
    Level6_2 = 18,
    /// Selects AV1 Level 6.3.
    Level6_3 = 19,
    /// Selects AV1 Level 7.0.
    Level7_0 = 20,
    /// Selects AV1 Level 7.1.
    Level7_1 = 21,
    /// Selects AV1 Level 7.2.
    Level7_2 = 22,
    /// Selects AV1 Level 7.3.
    Level7_3 = 23,
}

/// `enum v4l2_mpeg_cx2341x_video_spatial_filter_mode` —— CX2341x 控件菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegCx2341xVideoSpatialFilterMode {
    /// Uses the explicitly configured spatial filter strength.
    Manual = 0,
    /// Lets the CX2341x driver choose the spatial filter strength.
    Auto   = 1,
}

/// `enum v4l2_mpeg_cx2341x_video_luma_spatial_filter_type` —— CX2341x 控件菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegCx2341xVideoLumaSpatialFilterType {
    /// Disables luma spatial filtering.
    Off               = 0,
    /// Uses a one-dimensional horizontal luma filter.
    Hor1D             = 1,
    /// Uses a one-dimensional vertical luma filter.
    Vert1D            = 2,
    /// Uses a separable two-dimensional luma filter.
    HvSeparable2D     = 3,
    /// Uses a symmetric non-separable two-dimensional filter.
    SymNonSeparable2D = 4,
}

/// `enum v4l2_mpeg_cx2341x_video_chroma_spatial_filter_type` —— CX2341x 控件菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegCx2341xVideoChromaSpatialFilterType {
    /// Disables chroma spatial filtering.
    Off   = 0,
    /// Uses a one-dimensional horizontal chroma filter.
    Hor1D = 1,
}

/// `enum v4l2_mpeg_cx2341x_video_temporal_filter_mode` —— CX2341x 控件菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegCx2341xVideoTemporalFilterMode {
    /// Uses the explicitly configured temporal filter strength.
    Manual = 0,
    /// Lets the CX2341x driver choose the temporal filter strength.
    Auto   = 1,
}

/// `enum v4l2_mpeg_cx2341x_video_median_filter_type` —— CX2341x 控件菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegCx2341xVideoMedianFilterType {
    /// Disables median filtering.
    Off     = 0,
    /// Applies a horizontal median filter.
    Hor     = 1,
    /// Applies a vertical median filter.
    Vert    = 2,
    /// Applies both horizontal and vertical median filters.
    HorVert = 3,
    /// Applies a diagonal median filter.
    Diag    = 4,
}

/// `enum v4l2_mpeg_mfc51_video_frame_skip_mode` —— MFC51 控件菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegMfc51VideoFrameSkipMode {
    /// Disables MFC51 frame skipping.
    Disabled   = 0,
    /// Skips frames when the configured bitrate level is exceeded.
    LevelLimit = 1,
    /// Skips frames when the output buffer fills.
    BufLimit   = 2,
}

/// `enum v4l2_mpeg_mfc51_video_force_frame_type` —— MFC51 控件菜单项。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MpegMfc51VideoForceFrameType {
    /// Lets the MFC51 encoder choose the next frame type.
    Disabled = 0,
    /// Forces the next encoded frame to be an I frame.
    IFrame   = 1,
    /// Forces the next frame to be emitted without coded data.
    NotCoded = 2,
}

// ── 编解码类控制 ID ───────────────────────────────────────

/// V4L2 编解码类控制 ID（`V4L2_CID_CODEC_BASE` + 偏移）。
///
/// 设计：`V4L2_CID_MPEG_STREAM_TYPE = (V4L2_CTRL_CLASS_CODEC | 0x900) + 0`。
///
/// CX2341X 与 MFC51 驱动控件使用各自的基址（`CX2341X_CID_BASE` / `MFC51_CID_BASE`）。
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecClassCtrl {
    // MPEG 流，特定于复用流
    /// Control ID selecting the multiplexed MPEG container type.
    MpegStreamType       = CID_BASE,
    /// Control ID for the transport-stream Program Map Table PID.
    MpegStreamPidPmt     = CID_BASE + 1,
    /// Control ID for the transport-stream audio elementary PID.
    MpegStreamPidAudio   = CID_BASE + 2,
    /// Control ID for the transport-stream video elementary PID.
    MpegStreamPidVideo   = CID_BASE + 3,
    /// Control ID for the transport-stream clock-reference PID.
    MpegStreamPidPcr     = CID_BASE + 4,
    /// Control ID for the audio Packetized Elementary Stream ID.
    MpegStreamPesIdAudio = CID_BASE + 5,
    /// Control ID for the video Packetized Elementary Stream ID.
    MpegStreamPesIdVideo = CID_BASE + 6,
    /// Control ID selecting the MPEG vertical-blanking data format.
    MpegStreamVbiFmt     = CID_BASE + 7,

    // 特定于复用流的 MPEG 音频控件
    /// Control ID for the MPEG audio sampling frequency.
    MpegAudioSamplingFreq = CID_BASE + 100,
    /// Control ID selecting the MPEG audio encoding algorithm.
    MpegAudioEncoding    = CID_BASE + 101,
    /// Control ID for the MPEG-1 Audio Layer I bitrate.
    MpegAudioL1Bitrate   = CID_BASE + 102,
    /// Control ID for the MPEG-1 Audio Layer II bitrate.
    MpegAudioL2Bitrate   = CID_BASE + 103,
    /// Control ID for the MPEG-1 Audio Layer III bitrate.
    MpegAudioL3Bitrate   = CID_BASE + 104,
    /// Control ID selecting the MPEG audio channel-coding mode.
    MpegAudioMode        = CID_BASE + 105,
    /// Control ID for the audio mode-extension frequency bound.
    MpegAudioModeExtension = CID_BASE + 106,
    /// Control ID selecting audio pre-emphasis.
    MpegAudioEmphasis    = CID_BASE + 107,
    /// Control ID selecting MPEG audio CRC protection.
    MpegAudioCrc         = CID_BASE + 108,
    /// Control ID for muting the multiplexed MPEG audio stream.
    MpegAudioMute        = CID_BASE + 109,
    /// Control ID for the AAC audio encoding bitrate.
    MpegAudioAacBitrate  = CID_BASE + 110,
    /// Control ID for the AC-3 audio encoding bitrate.
    MpegAudioAc3Bitrate  = CID_BASE + 111,
    /// Control ID selecting MPEG audio decoder playback routing.
    MpegAudioDecPlayback = CID_BASE + 112,
    /// Control ID selecting multilingual decoder playback.
    MpegAudioDecMultilingualPlayback = CID_BASE + 113,

    // 特定于复用流的 MPEG 视频控件
    /// Control ID selecting the MPEG video encoding standard.
    MpegVideoEncoding    = CID_BASE + 200,
    /// Control ID for the encoded video display aspect ratio.
    MpegVideoAspect      = CID_BASE + 201,
    /// Control ID for the number of coded B frames.
    MpegVideoBFrames     = CID_BASE + 202,
    /// Control ID for the group-of-pictures size in frames.
    MpegVideoGopSize     = CID_BASE + 203,
    /// Control ID for closing each GOP with a reference frame.
    MpegVideoGopClosure  = CID_BASE + 204,
    /// Control ID selecting the MPEG telecine pulldown mode.
    MpegVideoPulldown    = CID_BASE + 205,
    /// Control ID selecting constant or variable bitrate mode.
    MpegVideoBitrateMode = CID_BASE + 206,
    /// Control ID for the average MPEG video bitrate.
    MpegVideoBitrate     = CID_BASE + 207,
    /// Control ID for the peak MPEG video bitrate.
    MpegVideoBitratePeak = CID_BASE + 208,
    /// Control ID for temporal frame-rate decimation.
    MpegVideoTemporalDecimation = CID_BASE + 209,
    /// Control ID for muting encoded video output.
    MpegVideoMute        = CID_BASE + 210,
    /// Control ID for muting luma and chroma samples.
    MpegVideoMuteYuv     = CID_BASE + 211,
    /// Control ID for decoder slice-interface mode.
    MpegVideoDecoderSliceInterface = CID_BASE + 212,
    /// Control ID for MPEG-4 decoder deblocking.
    MpegVideoDecoderMpeg4DeblockFilter = CID_BASE + 213,
    /// Control ID for macroblocks refreshed per intra period.
    MpegVideoCyclicIntraRefreshMb = CID_BASE + 214,
    /// Control ID enabling frame-level rate control.
    MpegVideoFrameRcEnable = CID_BASE + 215,
    /// Control ID selecting separate or joined sequence headers.
    MpegVideoHeaderMode  = CID_BASE + 216,
    /// Control ID for the maximum number of reference pictures.
    MpegVideoMaxRefPic   = CID_BASE + 217,
    /// Control ID enabling macroblock-level rate control.
    MpegVideoMbRcEnable  = CID_BASE + 218,
    /// Control ID for the maximum encoded bytes per slice.
    MpegVideoMultiSliceMaxBytes = CID_BASE + 219,
    /// Control ID for the maximum macroblocks per slice.
    MpegVideoMultiSliceMaxMb = CID_BASE + 220,
    /// Control ID selecting the multi-slice partition mode.
    MpegVideoMultiSliceMode = CID_BASE + 221,
    /// Control ID for the video buffering verifier size.
    MpegVideoVbvSize     = CID_BASE + 222,
    /// Control ID for the decoded frame presentation timestamp.
    MpegVideoDecPts      = CID_BASE + 223,
    /// Control ID for the decoded frame number.
    MpegVideoDecFrame    = CID_BASE + 224,
    /// Control ID for the initial video buffering delay.
    MpegVideoVbvDelay    = CID_BASE + 225,
    /// Control ID for repeating sequence headers.
    MpegVideoRepeatSeqHeader = CID_BASE + 226,
    /// Control ID for the horizontal motion-vector search range.
    MpegVideoMvHSearchRange = CID_BASE + 227,
    /// Control ID for the vertical motion-vector search range.
    MpegVideoMvVSearchRange = CID_BASE + 228,
    /// Control ID requesting an immediate key frame.
    MpegVideoForceKeyFrame = CID_BASE + 229,
    /// Control ID for the scalable-video base-layer priority.
    MpegVideoBaselayerPriorityId = CID_BASE + 230,
    /// Control ID for access-unit delimiter generation.
    MpegVideoAuDelimiter = CID_BASE + 231,
    /// Control ID for the number of long-term reference frames.
    MpegVideoLtrCount    = CID_BASE + 232,
    /// Control ID for the current frame's long-term reference index.
    MpegVideoFrameLtrIndex = CID_BASE + 233,
    /// Control ID enabling long-term reference frames.
    MpegVideoUseLtrFrames = CID_BASE + 234,
    /// Control ID for the decoder error-concealment color.
    MpegVideoDecConcealColor = CID_BASE + 235,
    /// Control ID for the intra-refresh period.
    MpegVideoIntraRefreshPeriod = CID_BASE + 236,
    /// Control ID selecting random or cyclic intra refresh.
    MpegVideoIntraRefreshPeriodType = CID_BASE + 237,
    /// Control ID enabling encoder background detection.
    MpegVideoBackgroundDetection = CID_BASE + 238,

    // MPEG-2 Part 2 (H.262) 编解码器控件
    /// Control ID for the MPEG-2 encoding level.
    MpegVideoMpeg2Level  = CID_BASE + 270,
    /// Control ID for the MPEG-2 encoding profile.
    MpegVideoMpeg2Profile = CID_BASE + 271,

    // FWHT 编解码器控件（vicodec 驱动）
    /// Control ID for the FWHT intra-frame quantization parameter.
    FwhtIFrameQp         = CID_BASE + 290,
    /// Control ID for the FWHT predicted-frame quantization parameter.
    FwhtPFrameQp         = CID_BASE + 291,

    // H.263
    /// Control ID for the H.263 I-frame quantization parameter.
    MpegVideoH263IFrameQp = CID_BASE + 300,
    /// Control ID for the H.263 P-frame quantization parameter.
    MpegVideoH263PFrameQp = CID_BASE + 301,
    /// Control ID for the H.263 B-frame quantization parameter.
    MpegVideoH263BFrameQp = CID_BASE + 302,
    /// Control ID for the minimum H.263 quantization parameter.
    MpegVideoH263MinQp   = CID_BASE + 303,
    /// Control ID for the maximum H.263 quantization parameter.
    MpegVideoH263MaxQp   = CID_BASE + 304,

    // H.264
    /// Control ID for the H.264 I-frame quantization parameter.
    MpegVideoH264IFrameQp = CID_BASE + 350,
    /// Control ID for the H.264 P-frame quantization parameter.
    MpegVideoH264PFrameQp = CID_BASE + 351,
    /// Control ID for the H.264 B-frame quantization parameter.
    MpegVideoH264BFrameQp = CID_BASE + 352,
    /// Control ID for the minimum H.264 quantization parameter.
    MpegVideoH264MinQp   = CID_BASE + 353,
    /// Control ID for the maximum H.264 quantization parameter.
    MpegVideoH264MaxQp   = CID_BASE + 354,
    /// Control ID enabling the H.264 8x8 transform.
    MpegVideoH264X8Transform = CID_BASE + 355,
    /// Control ID for the H.264 coded-picture-buffer size.
    MpegVideoH264CpbSize = CID_BASE + 356,
    /// Control ID selecting H.264 entropy coding.
    MpegVideoH264EntropyMode = CID_BASE + 357,
    /// Control ID for the H.264 I-frame period.
    MpegVideoH264IPeriod = CID_BASE + 358,
    /// Control ID selecting the H.264 level.
    MpegVideoH264Level   = CID_BASE + 359,
    /// Control ID for the H.264 deblocking alpha value.
    MpegVideoH264LoopFilterAlpha = CID_BASE + 360,
    /// Control ID for the H.264 deblocking beta value.
    MpegVideoH264LoopFilterBeta = CID_BASE + 361,
    /// Control ID selecting the H.264 deblocking filter mode.
    MpegVideoH264LoopFilterMode = CID_BASE + 362,
    /// Control ID selecting the H.264 profile.
    MpegVideoH264Profile = CID_BASE + 363,
    /// Control ID for the extended H.264 VUI SAR height.
    MpegVideoH264VuiExtSarHeight = CID_BASE + 364,
    /// Control ID for the extended H.264 VUI SAR width.
    MpegVideoH264VuiExtSarWidth = CID_BASE + 365,
    /// Control ID enabling H.264 VUI aspect-ratio signaling.
    MpegVideoH264VuiSarEnable = CID_BASE + 366,
    /// Control ID selecting the H.264 VUI aspect-ratio identifier.
    MpegVideoH264VuiSarIdc = CID_BASE + 367,
    /// Control ID enabling H.264 SEI frame packing.
    MpegVideoH264SeiFramePacking = CID_BASE + 368,
    /// Control ID for the SEI current-frame-zero flag.
    MpegVideoH264SeiFpCurrentFrame0 = CID_BASE + 369,
    /// Control ID for the SEI frame-packing arrangement.
    MpegVideoH264SeiFpArrangementType = CID_BASE + 370,
    /// Control ID enabling H.264 flexible macroblock ordering.
    MpegVideoH264Fmo     = CID_BASE + 371,
    /// Control ID selecting the H.264 FMO map type.
    MpegVideoH264FmoMapType = CID_BASE + 372,
    /// Control ID for H.264 FMO slice-group selection.
    MpegVideoH264FmoSliceGroup = CID_BASE + 373,
    /// Control ID for the H.264 FMO change direction.
    MpegVideoH264FmoChangeDirection = CID_BASE + 374,
    /// Control ID for the H.264 FMO change rate.
    MpegVideoH264FmoChangeRate = CID_BASE + 375,
    /// Control ID for the H.264 FMO run length.
    MpegVideoH264FmoRunLength = CID_BASE + 376,
    /// Control ID enabling H.264 arbitrary slice ordering.
    MpegVideoH264Aso     = CID_BASE + 377,
    /// Control ID configuring the H.264 slice order.
    MpegVideoH264AsoSliceOrder = CID_BASE + 378,
    /// Control ID enabling H.264 hierarchical coding.
    MpegVideoH264HierarchicalCoding = CID_BASE + 379,
    /// Control ID selecting the H.264 hierarchical frame type.
    MpegVideoH264HierarchicalCodingType = CID_BASE + 380,
    /// Control ID for the H.264 hierarchical layer count.
    MpegVideoH264HierarchicalCodingLayer = CID_BASE + 381,
    /// Control ID for hierarchical-layer QP values.
    MpegVideoH264HierarchicalCodingLayerQp = CID_BASE + 382,
    /// Control ID enabling constrained H.264 intra prediction.
    MpegVideoH264ConstrainedIntraPrediction = CID_BASE + 383,
    /// Control ID for the H.264 chroma QP index offset.
    MpegVideoH264ChromaQpIndexOffset = CID_BASE + 384,
    /// Control ID for the minimum H.264 I-frame QP.
    MpegVideoH264IFrameMinQp = CID_BASE + 385,
    /// Control ID for the maximum H.264 I-frame QP.
    MpegVideoH264IFrameMaxQp = CID_BASE + 386,
    /// Control ID for the minimum H.264 P-frame QP.
    MpegVideoH264PFrameMinQp = CID_BASE + 387,
    /// Control ID for the maximum H.264 P-frame QP.
    MpegVideoH264PFrameMaxQp = CID_BASE + 388,
    /// Control ID for the minimum H.264 B-frame QP.
    MpegVideoH264BFrameMinQp = CID_BASE + 389,
    /// Control ID for the maximum H.264 B-frame QP.
    MpegVideoH264BFrameMaxQp = CID_BASE + 390,
    /// Control ID for H.264 hierarchical layer 0 bitrate ratio.
    MpegVideoH264HierCodingL0Br = CID_BASE + 391,
    /// Control ID for H.264 hierarchical layer 1 bitrate ratio.
    MpegVideoH264HierCodingL1Br = CID_BASE + 392,
    /// Control ID for H.264 hierarchical layer 2 bitrate ratio.
    MpegVideoH264HierCodingL2Br = CID_BASE + 393,
    /// Control ID for H.264 hierarchical layer 3 bitrate ratio.
    MpegVideoH264HierCodingL3Br = CID_BASE + 394,
    /// Control ID for H.264 hierarchical layer 4 bitrate ratio.
    MpegVideoH264HierCodingL4Br = CID_BASE + 395,
    /// Control ID for H.264 hierarchical layer 5 bitrate ratio.
    MpegVideoH264HierCodingL5Br = CID_BASE + 396,
    /// Control ID for H.264 hierarchical layer 6 bitrate ratio.
    MpegVideoH264HierCodingL6Br = CID_BASE + 397,

    // MPEG-4 Part 2
    /// Control ID for the MPEG-4 I-frame quantization parameter.
    MpegVideoMpeg4IFrameQp = CID_BASE + 400,
    /// Control ID for the MPEG-4 P-frame quantization parameter.
    MpegVideoMpeg4PFrameQp = CID_BASE + 401,
    /// Control ID for the MPEG-4 B-frame quantization parameter.
    MpegVideoMpeg4BFrameQp = CID_BASE + 402,
    /// Control ID for the minimum MPEG-4 quantization parameter.
    MpegVideoMpeg4MinQp  = CID_BASE + 403,
    /// Control ID for the maximum MPEG-4 quantization parameter.
    MpegVideoMpeg4MaxQp  = CID_BASE + 404,
    /// Control ID selecting the MPEG-4 encoding level.
    MpegVideoMpeg4Level  = CID_BASE + 405,
    /// Control ID selecting the MPEG-4 encoding profile.
    MpegVideoMpeg4Profile = CID_BASE + 406,
    /// Control ID enabling MPEG-4 quarter-pel motion compensation.
    MpegVideoMpeg4Qpel   = CID_BASE + 407,

    // VP8 / VP9 流（虽非 MPEG，但归入此类）
    /// Control ID for the VPx token-partition count.
    MpegVideoVpxNumPartitions = CID_BASE + 500,
    /// Control ID disabling VPx 4x4 intra prediction modes.
    MpegVideoVpxImdDisable4x4 = CID_BASE + 501,
    /// Control ID for the VPx reference-frame count.
    MpegVideoVpxNumRefFrames = CID_BASE + 502,
    /// Control ID for the VPx loop-filter level.
    MpegVideoVpxFilterLevel = CID_BASE + 503,
    /// Control ID for the VPx loop-filter sharpness.
    MpegVideoVpxFilterSharpness = CID_BASE + 504,
    /// Control ID for the VPx golden-frame refresh period.
    MpegVideoVpxGoldenFrameRefPeriod = CID_BASE + 505,
    /// Control ID selecting the VPx golden-frame policy.
    MpegVideoVpxGoldenFrameSel = CID_BASE + 506,
    /// Control ID for the minimum VPx quantization parameter.
    MpegVideoVpxMinQp    = CID_BASE + 507,
    /// Control ID for the maximum VPx quantization parameter.
    MpegVideoVpxMaxQp    = CID_BASE + 508,
    /// Control ID for the VPx I-frame quantization parameter.
    MpegVideoVpxIFrameQp = CID_BASE + 509,
    /// Control ID for the VPx P-frame quantization parameter.
    MpegVideoVpxPFrameQp = CID_BASE + 510,
    /// Control ID selecting the VP8 encoding profile.
    MpegVideoVp8Profile  = CID_BASE + 511,
    /// Control ID selecting the VP9 encoding profile.
    MpegVideoVp9Profile  = CID_BASE + 512,
    /// Control ID selecting the VP9 encoding level.
    MpegVideoVp9Level    = CID_BASE + 513,

    // HEVC 编码
    /// Control ID for the minimum HEVC quantization parameter.
    MpegVideoHevcMinQp   = CID_BASE + 600,
    /// Control ID for the maximum HEVC quantization parameter.
    MpegVideoHevcMaxQp   = CID_BASE + 601,
    /// Control ID for the HEVC I-frame quantization parameter.
    MpegVideoHevcIFrameQp = CID_BASE + 602,
    /// Control ID for the HEVC P-frame quantization parameter.
    MpegVideoHevcPFrameQp = CID_BASE + 603,
    /// Control ID for the HEVC B-frame quantization parameter.
    MpegVideoHevcBFrameQp = CID_BASE + 604,
    /// Control ID for HEVC hierarchical-layer QP values.
    MpegVideoHevcHierQp  = CID_BASE + 605,
    /// Control ID for the HEVC hierarchical coding type.
    MpegVideoHevcHierCodingType = CID_BASE + 606,
    /// Control ID for the HEVC hierarchical layer count.
    MpegVideoHevcHierCodingLayer = CID_BASE + 607,
    /// Control ID for HEVC hierarchical layer 0 QP.
    MpegVideoHevcHierCodingL0Qp = CID_BASE + 608,
    /// Control ID for HEVC hierarchical layer 1 QP.
    MpegVideoHevcHierCodingL1Qp = CID_BASE + 609,
    /// Control ID for HEVC hierarchical layer 2 QP.
    MpegVideoHevcHierCodingL2Qp = CID_BASE + 610,
    /// Control ID for HEVC hierarchical layer 3 QP.
    MpegVideoHevcHierCodingL3Qp = CID_BASE + 611,
    /// Control ID for HEVC hierarchical layer 4 QP.
    MpegVideoHevcHierCodingL4Qp = CID_BASE + 612,
    /// Control ID for HEVC hierarchical layer 5 QP.
    MpegVideoHevcHierCodingL5Qp = CID_BASE + 613,
    /// Control ID for HEVC hierarchical layer 6 QP.
    MpegVideoHevcHierCodingL6Qp = CID_BASE + 614,
    /// Control ID selecting the HEVC encoding profile.
    MpegVideoHevcProfile = CID_BASE + 615,
    /// Control ID selecting the HEVC encoding level.
    MpegVideoHevcLevel   = CID_BASE + 616,
    /// Control ID for HEVC frame-rate resolution.
    MpegVideoHevcFrameRateResolution = CID_BASE + 617,
    /// Control ID selecting the HEVC tier.
    MpegVideoHevcTier    = CID_BASE + 618,
    /// Control ID for the HEVC maximum partition depth.
    MpegVideoHevcMaxPartitionDepth = CID_BASE + 619,
    /// Control ID selecting the HEVC loop-filter mode.
    MpegVideoHevcLoopFilterMode = CID_BASE + 620,
    /// Control ID for the HEVC luma beta offset divided by two.
    MpegVideoHevcLfBetaOffsetDiv2 = CID_BASE + 621,
    /// Control ID for the HEVC luma tc offset divided by two.
    MpegVideoHevcLfTcOffsetDiv2 = CID_BASE + 622,
    /// Control ID selecting the HEVC refresh-picture type.
    MpegVideoHevcRefreshType = CID_BASE + 623,
    /// Control ID for the HEVC refresh period.
    MpegVideoHevcRefreshPeriod = CID_BASE + 624,
    /// Control ID enabling HEVC lossless coding units.
    MpegVideoHevcLosslessCu = CID_BASE + 625,
    /// Control ID enabling constrained HEVC intra prediction.
    MpegVideoHevcConstIntraPred = CID_BASE + 626,
    /// Control ID enabling HEVC wavefront parallel processing.
    MpegVideoHevcWavefront = CID_BASE + 627,
    /// Control ID for the HEVC general-PB coding parameter.
    MpegVideoHevcGeneralPb = CID_BASE + 628,
    /// Control ID for the HEVC temporal identifier.
    MpegVideoHevcTemporalId = CID_BASE + 629,
    /// Control ID enabling HEVC strong intra smoothing.
    MpegVideoHevcStrongSmoothing = CID_BASE + 630,
    /// Control ID for the maximum HEVC merge-candidate count minus one.
    MpegVideoHevcMaxNumMergeMvMinus1 = CID_BASE + 631,
    /// Control ID enabling HEVC intra prediction-unit splitting.
    MpegVideoHevcIntraPuSplit = CID_BASE + 632,
    /// Control ID configuring HEVC temporal motion-vector prediction.
    MpegVideoHevcTmvPrediction = CID_BASE + 633,
    /// Control ID selecting start-code-free HEVC bitstream framing.
    MpegVideoHevcWithoutStartcode = CID_BASE + 634,
    /// Control ID selecting the HEVC NAL-unit length-field size.
    MpegVideoHevcSizeOfLengthField = CID_BASE + 635,
    /// Control ID for HEVC hierarchical layer 0 bitrate.
    MpegVideoHevcHierCodingL0Br = CID_BASE + 636,
    /// Control ID for HEVC hierarchical layer 1 bitrate.
    MpegVideoHevcHierCodingL1Br = CID_BASE + 637,
    /// Control ID for HEVC hierarchical layer 2 bitrate.
    MpegVideoHevcHierCodingL2Br = CID_BASE + 638,
    /// Control ID for HEVC hierarchical layer 3 bitrate.
    MpegVideoHevcHierCodingL3Br = CID_BASE + 639,
    /// Control ID for HEVC hierarchical layer 4 bitrate.
    MpegVideoHevcHierCodingL4Br = CID_BASE + 640,
    /// Control ID for HEVC hierarchical layer 5 bitrate.
    MpegVideoHevcHierCodingL5Br = CID_BASE + 641,
    /// Control ID for HEVC hierarchical layer 6 bitrate.
    MpegVideoHevcHierCodingL6Br = CID_BASE + 642,
    /// Control ID for the reference-frame count used by P frames.
    MpegVideoRefNumberForPFrames = CID_BASE + 643,
    /// Control ID for prepending SPS/PPS to IDR frames.
    MpegVideoPrependSpsppsToIdr = CID_BASE + 644,
    /// Control ID for constant-quality encoder mode.
    MpegVideoConstantQuality = CID_BASE + 645,
    /// Control ID selecting the encoder frame-skip policy.
    MpegVideoFrameSkipMode = CID_BASE + 646,
    /// Control ID for the minimum HEVC I-frame QP.
    MpegVideoHevcIFrameMinQp = CID_BASE + 647,
    /// Control ID for the maximum HEVC I-frame QP.
    MpegVideoHevcIFrameMaxQp = CID_BASE + 648,
    /// Control ID for the minimum HEVC P-frame QP.
    MpegVideoHevcPFrameMinQp = CID_BASE + 649,
    /// Control ID for the maximum HEVC P-frame QP.
    MpegVideoHevcPFrameMaxQp = CID_BASE + 650,
    /// Control ID for the minimum HEVC B-frame QP.
    MpegVideoHevcBFrameMinQp = CID_BASE + 651,
    /// Control ID for the maximum HEVC B-frame QP.
    MpegVideoHevcBFrameMaxQp = CID_BASE + 652,
    /// Control ID for decoder output-display delay.
    MpegVideoDecDisplayDelay = CID_BASE + 653,
    /// Control ID enabling decoder output-display delay.
    MpegVideoDecDisplayDelayEnable = CID_BASE + 654,
    /// Control ID selecting the AV1 encoding profile.
    MpegVideoAv1Profile  = CID_BASE + 655,
    /// Control ID selecting the AV1 encoding level.
    MpegVideoAv1Level    = CID_BASE + 656,
    /// Control ID for the encoder's average quantization parameter.
    MpegVideoAverageQp   = CID_BASE + 657,

    // CX2341x 驱动控件
    /// Control ID selecting manual or automatic spatial filtering.
    MpegCx2341xVideoSpatialFilterMode = CX2341X_CID_BASE,
    /// Control ID for the CX2341x spatial filter strength.
    MpegCx2341xVideoSpatialFilter = CX2341X_CID_BASE + 1,
    /// Control ID selecting the luma spatial filter shape.
    MpegCx2341xVideoLumaSpatialFilterType = CX2341X_CID_BASE + 2,
    /// Control ID selecting the chroma spatial filter shape.
    MpegCx2341xVideoChromaSpatialFilterType = CX2341X_CID_BASE + 3,
    /// Control ID selecting manual or automatic temporal filtering.
    MpegCx2341xVideoTemporalFilterMode = CX2341X_CID_BASE + 4,
    /// Control ID for the CX2341x temporal filter strength.
    MpegCx2341xVideoTemporalFilter = CX2341X_CID_BASE + 5,
    /// Control ID selecting the median-filter orientation.
    MpegCx2341xVideoMedianFilterType = CX2341X_CID_BASE + 6,
    /// Control ID for the lower luma median-filter threshold.
    MpegCx2341xVideoLumaMedianFilterBottom = CX2341X_CID_BASE + 7,
    /// Control ID for the upper luma median-filter threshold.
    MpegCx2341xVideoLumaMedianFilterTop = CX2341X_CID_BASE + 8,
    /// Control ID for the lower chroma median-filter threshold.
    MpegCx2341xVideoChromaMedianFilterBottom = CX2341X_CID_BASE + 9,
    /// Control ID for the upper chroma median-filter threshold.
    MpegCx2341xVideoChromaMedianFilterTop = CX2341X_CID_BASE + 10,
    /// Control ID for inserting CX2341x navigation packets.
    MpegCx2341xStreamInsertNavPackets = CX2341X_CID_BASE + 11,

    // Samsung MFC 5.1 驱动控件
    /// Control ID for the MFC51 H.264 decoder display delay.
    MpegMfc51VideoDecoderH264DisplayDelay = MFC51_CID_BASE,
    /// Control ID enabling MFC51 H.264 display delay.
    MpegMfc51VideoDecoderH264DisplayDelayEnable = MFC51_CID_BASE + 1,
    /// Control ID selecting the MFC51 frame-skip policy.
    MpegMfc51VideoFrameSkipMode = MFC51_CID_BASE + 2,
    /// Control ID forcing the next MFC51 frame type.
    MpegMfc51VideoForceFrameType = MFC51_CID_BASE + 3,
    /// Control ID enabling MFC51 output padding.
    MpegMfc51VideoPadding = MFC51_CID_BASE + 4,
    /// Control ID for the MFC51 YUV padding value.
    MpegMfc51VideoPaddingYuv = MFC51_CID_BASE + 5,
    /// Control ID for the MFC51 fixed target bitrate.
    MpegMfc51VideoRcFixedTargetBit = MFC51_CID_BASE + 6,
    /// Control ID for the MFC51 rate-control reaction coefficient.
    MpegMfc51VideoRcReactionCoeff = MFC51_CID_BASE + 7,
    /// Control ID for adaptive rate control on active scenes.
    MpegMfc51VideoH264AdaptiveRcActivity = MFC51_CID_BASE + 50,
    /// Control ID for adaptive rate control on dark scenes.
    MpegMfc51VideoH264AdaptiveRcDark = MFC51_CID_BASE + 51,
    /// Control ID for adaptive rate control on smooth scenes.
    MpegMfc51VideoH264AdaptiveRcSmooth = MFC51_CID_BASE + 52,
    /// Control ID for adaptive rate control on static scenes.
    MpegMfc51VideoH264AdaptiveRcStatic = MFC51_CID_BASE + 53,
    /// Control ID for the number of MFC51 reference pictures for P frames.
    MpegMfc51VideoH264NumRefPicForP = MFC51_CID_BASE + 54,
}

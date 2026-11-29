// FluxShare: opt-in NVDEC decoding (see crates/media/README.md, "Hardware video decoding").
#pragma once

#include <memory>

#include "api/video/video_codec_type.h"
#include "api/video_codecs/video_decoder.h"

namespace livekit_ffi {

// H.264 or VP8 decoder on NVDEC. It owns a reference to the process CUDA
// context from Configure() until Release()/destruction, so the context (and
// its ~30 MB) exists only while a hardware-decoded stream is being watched.
// Configure() fails (and Decode() asks for software fallback) when NVDEC is
// unavailable or errors, so wrap it in
// webrtc::CreateVideoDecoderSoftwareFallbackWrapper.
std::unique_ptr<webrtc::VideoDecoder> CreateFluxNvdecDecoder(
    webrtc::VideoCodecType codec);

}  // namespace livekit_ffi

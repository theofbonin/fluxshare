// FluxShare: opt-in hardware H.264 decoding on Windows (Media Foundation +
// D3D11/DXVA). See docs/gpu-decoding.md.
#pragma once

#include <memory>

#include "api/video_codecs/video_decoder.h"

namespace livekit_ffi {

// H.264 decoder on Microsoft's H.264 decoder MFT with a D3D11 device manager
// (DXVA). The D3D11 device and the MFT exist only between Configure() and
// Release()/destruction. Configure() fails and Decode() asks for software
// fallback on any error, so wrap it in
// webrtc::CreateVideoDecoderSoftwareFallbackWrapper.
std::unique_ptr<webrtc::VideoDecoder> CreateFluxMfH264Decoder();

}  // namespace livekit_ffi

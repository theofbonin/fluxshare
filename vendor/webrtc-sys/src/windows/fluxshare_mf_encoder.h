// FluxShare: opt-in hardware H.264 encoding on Windows (a Media Foundation
// hardware encoder MFT: NVIDIA, AMD or Intel). See crates/media/README.md.
#pragma once

#include <memory>

#include "api/environment/environment.h"
#include "api/video_codecs/video_encoder.h"

namespace livekit_ffi {

// Whether a hardware H.264 encoder MFT is registered (cached; enumerates MFTs
// once, activates none).
bool FluxMfH264EncoderAvailable();

// Constrained Baseline H.264 (packetization-mode 1, Annex B) on the first
// hardware encoder MFT that accepts the settings. The MFT exists only between
// InitEncode() and Release()/destruction. InitEncode() fails and Encode() asks
// for software fallback on any error, so wrap it in
// webrtc::CreateVideoEncoderSoftwareFallbackWrapper.
std::unique_ptr<webrtc::VideoEncoder> CreateFluxMfH264Encoder();

}  // namespace livekit_ffi

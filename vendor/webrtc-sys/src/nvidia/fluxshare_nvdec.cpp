// FluxShare: minimal NVDEC decoder for H.264 and VP8, built for low memory.
//
// Unlike nvidia/h264_decoder_impl.cpp (NvDecoder sample class) it
// - never throws (libwebrtc is built with -fno-exceptions; an exception
//   through libnvcuvid's parser callbacks would abort the process),
// - takes the CUDA context only while it is configured,
// - allocates only min_num_decode_surfaces decode surfaces and one output
//   surface, with no host frame queue: each picture is copied straight from
//   the mapped NVDEC surface into a pooled I420 buffer,
// - feeds whole frames with CUVID_PKT_ENDOFPICTURE (no re-feeding loop).
// Any failure makes Decode() return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE.
// Measurements and the reasoning: docs/gpu-decoding.md.

#include "fluxshare_nvdec.h"

#include <cuda.h>
#include <dlfcn.h>

#include <vector>

#if defined(__GLIBC__)
#include <malloc.h>
#endif

#include "api/video/i420_buffer.h"
#include "api/video/video_frame.h"
#include "common_video/include/video_frame_buffer_pool.h"
#include "cuda_context.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "nvcuvid.h"
#include "rtc_base/logging.h"
#include "third_party/libyuv/include/libyuv/planar_functions.h"

namespace livekit_ffi {
namespace {

// The lazy-load stubs for libcuda/libnvcuvid abort() if the library is
// missing, so check both can be loaded before the first cu*/cuvid* call.
bool NvdecLibrariesPresent() {
  for (const char* lib : {"libcuda.so.1", "libnvcuvid.so.1"}) {
    void* h = dlopen(lib, RTLD_LAZY | RTLD_LOCAL);
    if (!h) {
      RTC_LOG(LS_WARNING) << "FluxShare NVDEC: " << lib << " not found";
      return false;
    }
    dlclose(h);
  }
  return true;
}

class FluxNvdecDecoder final : public webrtc::VideoDecoder {
 public:
  explicit FluxNvdecDecoder(webrtc::VideoCodecType codec) : codec_(codec) {}
  ~FluxNvdecDecoder() override { Release(); }

  bool Configure(const Settings& settings) override {
    Release();
    if (settings.codec_type() != codec_ || !NvdecLibrariesPresent()) {
      return false;
    }
    CudaContext* cuda = CudaContext::GetInstance();
    if (!cuda->Initialize()) {
      return false;
    }
    has_context_ = true;
    ctx_ = cuda->GetContext();

    if (!Push()) {
      Release();
      return false;
    }
    caps_ = {};
    caps_.eCodecType = CuCodec();
    caps_.eChromaFormat = cudaVideoChromaFormat_420;
    caps_.nBitDepthMinus8 = 0;
    bool ok = cuvidGetDecoderCaps(&caps_) == CUDA_SUCCESS && caps_.bIsSupported;
    if (ok) {
      CUVIDPARSERPARAMS params = {};
      params.CodecType = CuCodec();
      params.ulMaxNumDecodeSurfaces = 1;  // raised by OnSequence's return value
      params.ulMaxDisplayDelay = 0;       // low latency: show each frame at once
      params.pUserData = this;
      params.pfnSequenceCallback = &FluxNvdecDecoder::SequenceProc;
      params.pfnDecodePicture = &FluxNvdecDecoder::DecodeProc;
      params.pfnDisplayPicture = &FluxNvdecDecoder::DisplayProc;
      ok = cuvidCreateVideoParser(&parser_, &params) == CUDA_SUCCESS;
    }
    cuCtxPopCurrent(nullptr);
    if (!ok) {
      RTC_LOG(LS_WARNING) << "FluxShare NVDEC: codec not supported, using "
                             "software decoding";
      Release();
      return false;
    }
    failed_ = false;
    RTC_LOG(LS_INFO) << "FluxShare NVDEC: decoder configured";
    return true;
  }

  int32_t Decode(const webrtc::EncodedImage& input,
                 bool /*missing_frames*/,
                 int64_t /*render_time_ms*/) override {
    if (!parser_ || failed_ || !callback_) {
      return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
    }
    if (!input.data() || input.size() == 0) {
      return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
    }
    if (!Push()) {
      return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
    }
    CUVIDSOURCEDATAPACKET packet = {};
    packet.payload = input.data();
    packet.payload_size = static_cast<unsigned long>(input.size());
    packet.flags = CUVID_PKT_TIMESTAMP | CUVID_PKT_ENDOFPICTURE;
    packet.timestamp = input.RtpTimestamp();
    color_space_ = input.ColorSpace() ? *input.ColorSpace()
                                      : std::optional<webrtc::ColorSpace>();
    if (cuvidParseVideoData(parser_, &packet) != CUDA_SUCCESS) {
      failed_ = true;
    }
    cuCtxPopCurrent(nullptr);
    if (failed_) {
      RTC_LOG(LS_WARNING) << "FluxShare NVDEC: decode failed, falling back "
                             "to software decoding";
      return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
    }
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t RegisterDecodeCompleteCallback(
      webrtc::DecodedImageCallback* callback) override {
    callback_ = callback;
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Release() override {
    bool had_context = has_context_;
    if (has_context_ && Push()) {
      if (parser_) {
        cuvidDestroyVideoParser(parser_);
      }
      if (decoder_) {
        cuvidDestroyDecoder(decoder_);
      }
      cuCtxPopCurrent(nullptr);
    }
    parser_ = nullptr;
    decoder_ = nullptr;
    width_ = height_ = surfaces_ = 0;
    pool_.Release();
    std::vector<uint8_t>().swap(uv_);
    if (has_context_) {
      has_context_ = false;
      ctx_ = nullptr;
      CudaContext::GetInstance()->Shutdown();
    }
#if defined(__GLIBC__)
    // Hand the CUDA driver's freed heap back to the OS now, not at some
    // later allocation (measured ~10 MB, docs/gpu-decoding.md).
    if (had_context) {
      malloc_trim(0);
    }
#else
    (void)had_context;
#endif
    return WEBRTC_VIDEO_CODEC_OK;
  }

  DecoderInfo GetDecoderInfo() const override {
    DecoderInfo info;
    info.implementation_name = "FluxShare NVDEC";
    info.is_hardware_accelerated = true;
    return info;
  }

 private:
  cudaVideoCodec CuCodec() const {
    return codec_ == webrtc::kVideoCodecVP8 ? cudaVideoCodec_VP8
                                            : cudaVideoCodec_H264;
  }

  bool Push() { return ctx_ && cuCtxPushCurrent(ctx_) == CUDA_SUCCESS; }

  static int CUDAAPI SequenceProc(void* self, CUVIDEOFORMAT* f) {
    return static_cast<FluxNvdecDecoder*>(self)->OnSequence(f);
  }
  static int CUDAAPI DecodeProc(void* self, CUVIDPICPARAMS* p) {
    auto* d = static_cast<FluxNvdecDecoder*>(self);
    if (!d->decoder_ || cuvidDecodePicture(d->decoder_, p) != CUDA_SUCCESS) {
      d->failed_ = true;
      return 0;
    }
    return 1;
  }
  static int CUDAAPI DisplayProc(void* self, CUVIDPARSERDISPINFO* i) {
    return static_cast<FluxNvdecDecoder*>(self)->OnDisplay(i);
  }

  // Returns the decode surface count for the parser (> 1), or 0 on failure.
  int OnSequence(CUVIDEOFORMAT* f) {
    const int w = f->display_area.right - f->display_area.left;
    const int h = f->display_area.bottom - f->display_area.top;
    const int surfaces = f->min_num_decode_surfaces;
    if (f->chroma_format != cudaVideoChromaFormat_420 ||
        f->bit_depth_luma_minus8 != 0 || w <= 0 || h <= 0 ||
        f->coded_width > caps_.nMaxWidth ||
        f->coded_height > caps_.nMaxHeight ||
        (f->coded_width >> 4) * (f->coded_height >> 4) > caps_.nMaxMBCount ||
        !(caps_.nOutputFormatMask & (1 << cudaVideoSurfaceFormat_NV12))) {
      RTC_LOG(LS_WARNING) << "FluxShare NVDEC: unsupported stream "
                          << f->coded_width << "x" << f->coded_height;
      failed_ = true;
      return 0;
    }
    if (decoder_ && w == width_ && h == height_ &&
        static_cast<int>(f->coded_width) == coded_width_ &&
        static_cast<int>(f->coded_height) == coded_height_ &&
        surfaces <= surfaces_) {
      return surfaces_;
    }
    if (decoder_) {
      cuvidDestroyDecoder(decoder_);
      decoder_ = nullptr;
    }
    CUVIDDECODECREATEINFO ci = {};
    ci.CodecType = f->codec;
    ci.ChromaFormat = f->chroma_format;
    ci.OutputFormat = cudaVideoSurfaceFormat_NV12;
    ci.bitDepthMinus8 = 0;
    ci.DeinterlaceMode = f->progressive_sequence
                             ? cudaVideoDeinterlaceMode_Weave
                             : cudaVideoDeinterlaceMode_Adaptive;
    ci.ulCreationFlags = cudaVideoCreate_PreferCUVID;
    ci.ulNumDecodeSurfaces = surfaces;
    ci.ulNumOutputSurfaces = 1;  // one mapped frame at a time
    ci.ulWidth = ci.ulMaxWidth = f->coded_width;
    ci.ulHeight = ci.ulMaxHeight = f->coded_height;
    ci.display_area.left = static_cast<short>(f->display_area.left);
    ci.display_area.top = static_cast<short>(f->display_area.top);
    ci.display_area.right = static_cast<short>(f->display_area.right);
    ci.display_area.bottom = static_cast<short>(f->display_area.bottom);
    ci.ulTargetWidth = w;
    ci.ulTargetHeight = h;
    if (cuvidCreateDecoder(&decoder_, &ci) != CUDA_SUCCESS) {
      RTC_LOG(LS_WARNING) << "FluxShare NVDEC: cuvidCreateDecoder failed";
      decoder_ = nullptr;
      failed_ = true;
      return 0;
    }
    width_ = w;
    height_ = h;
    coded_width_ = f->coded_width;
    coded_height_ = f->coded_height;
    surfaces_ = surfaces;
    RTC_LOG(LS_INFO) << "FluxShare NVDEC: " << w << "x" << h << ", "
                     << surfaces << " decode surfaces";
    return surfaces;
  }

  int OnDisplay(CUVIDPARSERDISPINFO* info) {
    CUVIDPROCPARAMS proc = {};
    proc.progressive_frame = info->progressive_frame;
    proc.top_field_first = info->top_field_first;
    proc.unpaired_field = info->repeat_first_field < 0;
    unsigned long long src = 0;
    unsigned int pitch = 0;
    if (cuvidMapVideoFrame64(decoder_, info->picture_index, &src, &pitch,
                             &proc) != CUDA_SUCCESS) {
      failed_ = true;
      return 0;
    }
    webrtc::scoped_refptr<webrtc::I420Buffer> out =
        pool_.CreateI420Buffer(width_, height_);
    const int chroma_w = (width_ + 1) / 2;
    const int chroma_h = (height_ + 1) / 2;
    uv_.resize(static_cast<size_t>(chroma_w) * 2 * chroma_h);
    bool ok = out != nullptr;
    if (ok) {
      // Luma straight into the I420 buffer, interleaved chroma into a small
      // staging buffer (the surface's UV plane starts after the
      // 2-aligned luma height).
      CUDA_MEMCPY2D m = {};
      m.srcMemoryType = CU_MEMORYTYPE_DEVICE;
      m.srcDevice = src;
      m.srcPitch = pitch;
      m.dstMemoryType = CU_MEMORYTYPE_HOST;
      m.dstHost = out->MutableDataY();
      m.dstPitch = out->StrideY();
      m.WidthInBytes = width_;
      m.Height = height_;
      ok = cuMemcpy2D(&m) == CUDA_SUCCESS;
      m.srcDevice = src + static_cast<unsigned long long>(pitch) *
                              ((height_ + 1) & ~1);
      m.dstHost = uv_.data();
      m.dstPitch = chroma_w * 2;
      m.WidthInBytes = chroma_w * 2;
      m.Height = chroma_h;
      ok = ok && cuMemcpy2D(&m) == CUDA_SUCCESS;
    }
    cuvidUnmapVideoFrame64(decoder_, src);
    if (!ok) {
      failed_ = true;
      return 0;
    }
    libyuv::SplitUVPlane(uv_.data(), chroma_w * 2, out->MutableDataU(),
                         out->StrideU(), out->MutableDataV(), out->StrideV(),
                         chroma_w, chroma_h);
    webrtc::VideoFrame frame =
        webrtc::VideoFrame::Builder()
            .set_video_frame_buffer(out)
            .set_timestamp_rtp(static_cast<uint32_t>(info->timestamp))
            .set_color_space(color_space_)
            .build();
    callback_->Decoded(frame, std::nullopt, std::nullopt);
    return 1;
  }

  const webrtc::VideoCodecType codec_;
  bool has_context_ = false;
  CUcontext ctx_ = nullptr;
  CUVIDDECODECAPS caps_ = {};
  CUvideoparser parser_ = nullptr;
  CUvideodecoder decoder_ = nullptr;
  int width_ = 0, height_ = 0, coded_width_ = 0, coded_height_ = 0;
  int surfaces_ = 0;
  bool failed_ = false;
  std::optional<webrtc::ColorSpace> color_space_;
  std::vector<uint8_t> uv_;
  webrtc::VideoFrameBufferPool pool_{false};
  webrtc::DecodedImageCallback* callback_ = nullptr;
};

}  // namespace

std::unique_ptr<webrtc::VideoDecoder> CreateFluxNvdecDecoder(
    webrtc::VideoCodecType codec) {
  return std::make_unique<FluxNvdecDecoder>(codec);
}

}  // namespace livekit_ffi

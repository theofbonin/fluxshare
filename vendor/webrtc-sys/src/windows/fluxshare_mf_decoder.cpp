// FluxShare: H.264 decoding with Microsoft's H.264 decoder MFT on a D3D11
// device (DXVA). Decoded NV12 surfaces are copied back to system memory
// (staging texture) and converted into pooled I420 buffers, so the rest of
// the pipeline is unchanged. Any failure makes Configure() return false or
// Decode() return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE.

#include "fluxshare_mf_decoder.h"

#include <windows.h>

#include <codecapi.h>
#include <d3d11.h>
#include <mfapi.h>
#include <mferror.h>
#include <mfidl.h>
#include <mftransform.h>
#include <wmcodecdsp.h>
#include <wrl/client.h>

#include <algorithm>
#include <cstring>
#include <deque>

#include "api/video/i420_buffer.h"
#include "api/video/video_frame.h"
#include "common_video/include/video_frame_buffer_pool.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "rtc_base/logging.h"
#include "third_party/libyuv/include/libyuv/convert.h"

namespace livekit_ffi {
namespace {

using Microsoft::WRL::ComPtr;

class FluxMfH264Decoder final : public webrtc::VideoDecoder {
 public:
  ~FluxMfH264Decoder() override { Release(); }

  bool Configure(const Settings& settings) override {
    Release();
    if (settings.codec_type() != webrtc::kVideoCodecH264) {
      return false;
    }
    // COM on the decoder thread, once (never uninitialized: Release() may
    // run on another thread).
    thread_local const HRESULT co = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    (void)co;
    if (FAILED(MFStartup(MF_VERSION, MFSTARTUP_LITE))) {
      Release();
      return false;
    }
    mf_started_ = true;
    if (!Init(settings)) {
      RTC_LOG(LS_WARNING) << "FluxShare MF: hardware H.264 decoder "
                             "unavailable, using software decoding";
      Release();
      return false;
    }
    failed_ = false;
    RTC_LOG(LS_INFO) << "FluxShare MF: decoder configured";
    return true;
  }

  int32_t Decode(const webrtc::EncodedImage& input,
                 bool /*missing_frames*/,
                 int64_t /*render_time_ms*/) override {
    if (!mft_ || failed_ || !callback_) {
      return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
    }
    if (!input.data() || input.size() == 0) {
      return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
    }
    color_space_ = input.ColorSpace() ? *input.ColorSpace()
                                      : std::optional<webrtc::ColorSpace>();
    ComPtr<IMFSample> sample = MakeSample(input);
    HRESULT hr = sample ? mft_->ProcessInput(0, sample.Get(), 0) : E_FAIL;
    if (hr == MF_E_NOTACCEPTING) {
      if (Drain()) {
        hr = mft_->ProcessInput(0, sample.Get(), 0);
      }
    }
    if (SUCCEEDED(hr)) {
      pending_.push_back(input.RtpTimestamp());
      if (pending_.size() > 32) {
        pending_.pop_front();
      }
    }
    if (FAILED(hr) || !Drain()) {
      RTC_LOG(LS_WARNING) << "FluxShare MF: decode failed (hr "
                          << static_cast<long>(hr)
                          << "), falling back to software decoding";
      failed_ = true;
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
    mft_.Reset();
    staging_.Reset();
    manager_.Reset();
    device_.Reset();
    pool_.Release();
    pending_.clear();
    if (mf_started_) {
      MFShutdown();
      mf_started_ = false;
    }
    return WEBRTC_VIDEO_CODEC_OK;
  }

  DecoderInfo GetDecoderInfo() const override {
    DecoderInfo info;
    info.implementation_name = "FluxShare Media Foundation";
    info.is_hardware_accelerated = true;
    return info;
  }

 private:
  bool Init(const Settings& settings) {
    const D3D_FEATURE_LEVEL levels[] = {
        D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0};
    HRESULT hr = D3D11CreateDevice(
        nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr,
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT, levels, ARRAYSIZE(levels),
        D3D11_SDK_VERSION, &device_, nullptr, nullptr);
    if (hr == E_INVALIDARG) {  // runtime without 11_1
      hr = D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr,
                             D3D11_CREATE_DEVICE_VIDEO_SUPPORT, levels + 1,
                             ARRAYSIZE(levels) - 1, D3D11_SDK_VERSION, &device_,
                             nullptr, nullptr);
    }
    if (FAILED(hr)) {
      return false;
    }
    // The MFT uses the device from its own threads.
    ComPtr<ID3D10Multithread> multithread;
    if (SUCCEEDED(device_.As(&multithread))) {
      multithread->SetMultithreadProtected(TRUE);
    }
    UINT token = 0;
    if (FAILED(MFCreateDXGIDeviceManager(&token, &manager_)) ||
        FAILED(manager_->ResetDevice(device_.Get(), token))) {
      return false;
    }
    if (FAILED(CoCreateInstance(CLSID_MSH264DecoderMFT, nullptr,
                                CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&mft_)))) {
      return false;
    }
    ComPtr<IMFAttributes> attributes;
    UINT32 d3d11_aware = 0;
    if (FAILED(mft_->GetAttributes(&attributes)) ||
        FAILED(attributes->GetUINT32(MF_SA_D3D11_AWARE, &d3d11_aware)) ||
        !d3d11_aware) {
      return false;
    }
    attributes->SetUINT32(MF_LOW_LATENCY, TRUE);  // no output reordering delay
    if (FAILED(mft_->ProcessMessage(
            MFT_MESSAGE_SET_D3D_MANAGER,
            reinterpret_cast<ULONG_PTR>(manager_.Get())))) {
      return false;
    }

    ComPtr<IMFMediaType> in;
    if (FAILED(MFCreateMediaType(&in))) {
      return false;
    }
    in->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
    in->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_H264);
    in->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
    const webrtc::RenderResolution res = settings.max_render_resolution();
    if (res.Valid()) {
      MFSetAttributeSize(in.Get(), MF_MT_FRAME_SIZE, res.Width(), res.Height());
    }
    if (FAILED(mft_->SetInputType(0, in.Get(), 0)) || !SetOutputType()) {
      return false;
    }
    return SUCCEEDED(
               mft_->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)) &&
           SUCCEEDED(
               mft_->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0));
  }

  // Picks NV12 output (again after a stream change) and reads its geometry.
  bool SetOutputType() {
    for (DWORD i = 0;; ++i) {
      ComPtr<IMFMediaType> type;
      if (FAILED(mft_->GetOutputAvailableType(0, i, &type))) {
        return false;
      }
      GUID subtype = {};
      if (FAILED(type->GetGUID(MF_MT_SUBTYPE, &subtype)) ||
          subtype != MFVideoFormat_NV12) {
        continue;
      }
      if (FAILED(mft_->SetOutputType(0, type.Get(), 0))) {
        return false;
      }
      UINT32 w = 0, h = 0;
      MFGetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, &w, &h);
      frame_height_ = static_cast<int>(h);
      width_ = static_cast<int>(w);
      height_ = static_cast<int>(h);
      MFVideoArea area = {};
      if (SUCCEEDED(type->GetBlob(MF_MT_MINIMUM_DISPLAY_APERTURE,
                                  reinterpret_cast<UINT8*>(&area),
                                  sizeof(area), nullptr)) &&
          area.Area.cx > 0 && area.Area.cy > 0) {
        width_ = area.Area.cx;
        height_ = area.Area.cy;
      }
      MFT_OUTPUT_STREAM_INFO info = {};
      if (FAILED(mft_->GetOutputStreamInfo(0, &info))) {
        return false;
      }
      mft_allocates_ = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES |
                                       MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES);
      output_size_ = info.cbSize;
      return width_ > 0 && height_ > 0;
    }
  }

  ComPtr<IMFSample> MakeSample(const webrtc::EncodedImage& input) {
    ComPtr<IMFMediaBuffer> buffer;
    const DWORD size = static_cast<DWORD>(input.size());
    if (FAILED(MFCreateMemoryBuffer(size, &buffer))) {
      return nullptr;
    }
    BYTE* data = nullptr;
    if (FAILED(buffer->Lock(&data, nullptr, nullptr))) {
      return nullptr;
    }
    std::memcpy(data, input.data(), size);
    buffer->Unlock();
    buffer->SetCurrentLength(size);
    ComPtr<IMFSample> sample;
    if (FAILED(MFCreateSample(&sample)) ||
        FAILED(sample->AddBuffer(buffer.Get()))) {
      return nullptr;
    }
    // The RTP timestamp rides along as the sample time.
    sample->SetSampleTime(static_cast<LONGLONG>(input.RtpTimestamp()));
    return sample;
  }

  // Delivers every frame the MFT has ready. False on error.
  bool Drain() {
    for (;;) {
      MFT_OUTPUT_DATA_BUFFER out = {};
      ComPtr<IMFSample> own;
      if (!mft_allocates_) {
        ComPtr<IMFMediaBuffer> buffer;
        if (FAILED(MFCreateSample(&own)) ||
            FAILED(MFCreateMemoryBuffer(output_size_, &buffer)) ||
            FAILED(own->AddBuffer(buffer.Get()))) {
          return false;
        }
        out.pSample = own.Get();
      }
      DWORD status = 0;
      const HRESULT hr = mft_->ProcessOutput(0, 1, &out, &status);
      if (out.pEvents) {
        out.pEvents->Release();
      }
      ComPtr<IMFSample> sample;
      if (mft_allocates_) {
        sample.Attach(out.pSample);  // we own the MFT's reference
      } else {
        sample = own;
      }
      if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) {
        return true;
      }
      if (hr == MF_E_TRANSFORM_STREAM_CHANGE) {
        if (!SetOutputType()) {
          return false;
        }
        continue;
      }
      if (FAILED(hr) || !sample || !Deliver(sample.Get())) {
        return false;
      }
    }
  }

  // RTP timestamp of a decoded frame: its sample time if the MFT kept it
  // (Windows' decoder does), else the oldest input still pending (frames come
  // out in input order: real-time streams have no B-frames). libwebrtc drops
  // frames whose timestamp it does not know.
  uint32_t TakeTimestamp(IMFSample* sample) {
    LONGLONG time = -1;
    sample->GetSampleTime(&time);
    auto it = std::find(pending_.begin(), pending_.end(),
                        static_cast<uint32_t>(time));
    if (time < 0 || it == pending_.end()) {
      it = pending_.begin();
    }
    if (it == pending_.end()) {
      return static_cast<uint32_t>(time);
    }
    const uint32_t rtp = *it;
    pending_.erase(pending_.begin(), it + 1);
    return rtp;
  }

  bool Deliver(IMFSample* sample) {
    const uint32_t rtp_timestamp = TakeTimestamp(sample);
    ComPtr<IMFMediaBuffer> buffer;
    if (FAILED(sample->GetBufferByIndex(0, &buffer))) {
      return false;
    }
    webrtc::scoped_refptr<webrtc::I420Buffer> i420 =
        pool_.CreateI420Buffer(width_, height_);
    if (!i420) {
      return false;
    }
    ComPtr<IMFDXGIBuffer> dxgi;
    const bool ok = SUCCEEDED(buffer.As(&dxgi))
                        ? ReadTexture(dxgi.Get(), i420.get())
                        : ReadMemory(buffer.Get(), i420.get());
    if (!ok) {
      return false;
    }
    webrtc::VideoFrame frame =
        webrtc::VideoFrame::Builder()
            .set_video_frame_buffer(i420)
            .set_timestamp_rtp(rtp_timestamp)
            .set_color_space(color_space_)
            .build();
    callback_->Decoded(frame, std::nullopt, std::nullopt);
    return true;
  }

  // NV12 (UV plane `plane_height` rows after Y) -> I420.
  bool Convert(const BYTE* data, int pitch, int plane_height,
               webrtc::I420Buffer* out) {
    return pitch > 0 && plane_height >= height_ &&
           libyuv::NV12ToI420(data, pitch, data + pitch * plane_height, pitch,
                              out->MutableDataY(), out->StrideY(),
                              out->MutableDataU(), out->StrideU(),
                              out->MutableDataV(), out->StrideV(), width_,
                              height_) == 0;
  }

  // DXVA output: copy the decoded subresource into a CPU-readable staging
  // texture (kept and reused while the size stays the same), then map it.
  bool ReadTexture(IMFDXGIBuffer* dxgi, webrtc::I420Buffer* out) {
    ComPtr<ID3D11Texture2D> texture;
    UINT index = 0;
    if (FAILED(dxgi->GetResource(IID_PPV_ARGS(&texture))) ||
        FAILED(dxgi->GetSubresourceIndex(&index))) {
      return false;
    }
    D3D11_TEXTURE2D_DESC desc = {};
    texture->GetDesc(&desc);
    if (staging_) {
      D3D11_TEXTURE2D_DESC have = {};
      staging_->GetDesc(&have);
      if (have.Width != desc.Width || have.Height != desc.Height ||
          have.Format != desc.Format) {
        staging_.Reset();
      }
    }
    if (!staging_) {
      D3D11_TEXTURE2D_DESC sd = desc;
      sd.MipLevels = 1;
      sd.ArraySize = 1;
      sd.SampleDesc = {1, 0};
      sd.Usage = D3D11_USAGE_STAGING;
      sd.BindFlags = 0;
      sd.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
      sd.MiscFlags = 0;
      if (FAILED(device_->CreateTexture2D(&sd, nullptr, &staging_))) {
        return false;
      }
    }
    ComPtr<ID3D11DeviceContext> context;
    device_->GetImmediateContext(&context);
    context->CopySubresourceRegion(staging_.Get(), 0, 0, 0, 0, texture.Get(),
                                   index, nullptr);
    D3D11_MAPPED_SUBRESOURCE mapped = {};
    if (FAILED(context->Map(staging_.Get(), 0, D3D11_MAP_READ, 0, &mapped))) {
      return false;
    }
    const bool ok =
        Convert(static_cast<const BYTE*>(mapped.pData),
                static_cast<int>(mapped.RowPitch), static_cast<int>(desc.Height),
                out);
    context->Unmap(staging_.Get(), 0);
    return ok;
  }

  // System-memory output (the MFT did not use the D3D11 device).
  bool ReadMemory(IMFMediaBuffer* buffer, webrtc::I420Buffer* out) {
    BYTE* data = nullptr;
    LONG pitch = 0;
    ComPtr<IMF2DBuffer> buffer2d;
    if (SUCCEEDED(buffer->QueryInterface(IID_PPV_ARGS(&buffer2d))) &&
        SUCCEEDED(buffer2d->Lock2D(&data, &pitch))) {
      const bool ok = Convert(data, pitch, frame_height_, out);
      buffer2d->Unlock2D();
      return ok;
    }
    if (FAILED(buffer->Lock(&data, nullptr, nullptr))) {
      return false;
    }
    const bool ok = Convert(data, width_, frame_height_, out);
    buffer->Unlock();
    return ok;
  }


  bool mf_started_ = false;
  bool failed_ = false;
  ComPtr<ID3D11Device> device_;
  ComPtr<IMFDXGIDeviceManager> manager_;
  ComPtr<IMFTransform> mft_;
  ComPtr<ID3D11Texture2D> staging_;
  bool mft_allocates_ = false;
  DWORD output_size_ = 0;
  int width_ = 0, height_ = 0, frame_height_ = 0;
  std::optional<webrtc::ColorSpace> color_space_;
  std::deque<uint32_t> pending_;
  webrtc::VideoFrameBufferPool pool_{false};
  webrtc::DecodedImageCallback* callback_ = nullptr;
};

}  // namespace

std::unique_ptr<webrtc::VideoDecoder> CreateFluxMfH264Decoder() {
  return std::make_unique<FluxMfH264Decoder>();
}

}  // namespace livekit_ffi

// FluxShare: H.264 encoding on a hardware Media Foundation encoder MFT
// (NVIDIA, AMD and Intel drivers register one). Frames are converted to NV12
// in system memory; the MFT uploads them itself. Hardware MFTs are
// asynchronous: they ask for input (METransformNeedInput) and announce output
// (METransformHaveOutput) through events, which a small callback counts. All
// MFT calls happen on the encoder thread, which waits a little for each
// output so frames leave without an extra frame of delay. Any failure makes
// InitEncode() fail or Encode() return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE.

#include "fluxshare_mf_encoder.h"

#include <windows.h>

#include <codecapi.h>
#include <mfapi.h>
#include <mferror.h>
#include <mfidl.h>
#include <mftransform.h>
#include <strmif.h>  // ICodecAPI
#include <wrl/client.h>

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstring>
#include <deque>
#include <memory>
#include <mutex>
#include <optional>
#include <span>
#include <string>
#include <vector>

#include "api/video/encoded_image.h"
#include "api/video/i420_buffer.h"
#include "api/video/video_frame.h"
#include "common_video/h264/h264_bitstream_parser.h"
#include "common_video/h264/h264_common.h"
#include "modules/video_coding/include/video_codec_interface.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "rtc_base/logging.h"
#include "third_party/libyuv/include/libyuv/convert_from.h"

namespace livekit_ffi {
namespace {

using Microsoft::WRL::ComPtr;

// COM on the calling thread, once per thread (never uninitialized).
void EnsureCom() {
  thread_local const HRESULT co = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
  (void)co;
}

// Events of an asynchronous MFT, counted by EventCallback.
struct MftEvents {
  std::mutex mu;
  std::condition_variable cv;
  int need_input = 0;
  int have_output = 0;
  bool error = false;
  bool stopping = false;  // set before the MFT is shut down
  bool done = false;      // the callback will not be invoked again
};

class EventCallback final : public IMFAsyncCallback {
 public:
  EventCallback(ComPtr<IMFMediaEventGenerator> generator,
                std::shared_ptr<MftEvents> events)
      : generator_(std::move(generator)), events_(std::move(events)) {}

  bool Start() {
    if (SUCCEEDED(generator_->BeginGetEvent(this, nullptr))) {
      return true;
    }
    generator_.Reset();
    return false;
  }

  STDMETHODIMP QueryInterface(REFIID riid, void** out) override {
    if (riid == __uuidof(IUnknown) || riid == __uuidof(IMFAsyncCallback)) {
      *out = static_cast<IMFAsyncCallback*>(this);
      AddRef();
      return S_OK;
    }
    *out = nullptr;
    return E_NOINTERFACE;
  }
  STDMETHODIMP_(ULONG) AddRef() override { return ++refs_; }
  STDMETHODIMP_(ULONG) Release() override {
    const ULONG refs = --refs_;
    if (refs == 0) {
      delete this;
    }
    return refs;
  }
  STDMETHODIMP GetParameters(DWORD*, DWORD*) override { return E_NOTIMPL; }

  STDMETHODIMP Invoke(IMFAsyncResult* result) override {
    ComPtr<IMFMediaEvent> event;
    HRESULT hr = generator_->EndGetEvent(result, &event);
    MediaEventType type = MEUnknown;
    HRESULT status = S_OK;
    if (SUCCEEDED(hr)) {
      event->GetType(&type);
      event->GetStatus(&status);
    }
    bool rearm = false;
    {
      std::lock_guard<std::mutex> lock(events_->mu);
      if (FAILED(hr) || events_->stopping) {
        if (!events_->stopping) {
          events_->error = true;
        }
      } else if (FAILED(status) || type == MEError) {
        events_->error = true;
        rearm = true;
      } else {
        if (type == METransformNeedInput) {
          ++events_->need_input;
        } else if (type == METransformHaveOutput) {
          ++events_->have_output;
        }
        rearm = true;
      }
      if (rearm && FAILED(generator_->BeginGetEvent(this, nullptr))) {
        events_->error = true;
        rearm = false;
      }
      if (!rearm) {
        events_->done = true;
      }
    }
    events_->cv.notify_all();
    if (!rearm) {
      generator_.Reset();  // breaks the MFT <-> callback reference cycle
    }
    return S_OK;
  }

 private:
  ~EventCallback() = default;

  std::atomic<ULONG> refs_{1};
  ComPtr<IMFMediaEventGenerator> generator_;
  std::shared_ptr<MftEvents> events_;
};

void SetCodecUint(ICodecAPI* api, const GUID& key, ULONG value) {
  VARIANT v = {};  // VT_EMPTY; no oleaut32 needed
  v.vt = VT_UI4;
  v.ulVal = value;
  api->SetValue(&key, &v);  // optional: some MFTs lack some properties
}

void SetCodecBool(ICodecAPI* api, const GUID& key, bool value) {
  VARIANT v = {};  // VT_EMPTY; no oleaut32 needed
  v.vt = VT_BOOL;
  v.boolVal = value ? VARIANT_TRUE : VARIANT_FALSE;
  api->SetValue(&key, &v);
}

// Enumerated hardware H.264 encoder MFTs (NV12 in), best first. The caller
// releases each entry and CoTaskMemFree()s the array.
HRESULT EnumHardwareEncoders(IMFActivate*** activates, UINT32* count) {
  MFT_REGISTER_TYPE_INFO in = {MFMediaType_Video, MFVideoFormat_NV12};
  MFT_REGISTER_TYPE_INFO out = {MFMediaType_Video, MFVideoFormat_H264};
  return MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER,
                   MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, &in,
                   &out, activates, count);
}

// One input frame waiting for its output, matched by sample time.
struct PendingFrame {
  LONGLONG sample_time;
  uint32_t rtp_timestamp;
  int64_t ntp_time_ms;
  int64_t render_time_ms;
  webrtc::VideoRotation rotation;
  std::optional<webrtc::ColorSpace> color_space;
};

class FluxMfH264Encoder final : public webrtc::VideoEncoder {
 public:
  ~FluxMfH264Encoder() override { Release(); }

  int32_t InitEncode(const webrtc::VideoCodec* codec,
                     const Settings& /*settings*/) override {
    Release();
    if (!codec || codec->codecType != webrtc::kVideoCodecH264 ||
        codec->width < 2 || codec->height < 2 || codec->maxFramerate == 0) {
      return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
    }
    EnsureCom();
    if (FAILED(MFStartup(MF_VERSION, MFSTARTUP_LITE))) {
      return WEBRTC_VIDEO_CODEC_ERROR;
    }
    mf_started_ = true;
    // NV12 needs even sizes: an odd last row/column is cropped.
    width_ = codec->width & ~1;
    height_ = codec->height & ~1;
    fps_ = codec->maxFramerate;
    bitrate_bps_ = (codec->startBitrate ? codec->startBitrate
                                        : codec->maxBitrate) * 1000;
    if (bitrate_bps_ == 0) {
      bitrate_bps_ = 2'000'000;
    }
    if (!CreateMft()) {
      RTC_LOG(LS_WARNING) << "FluxShare MF: no usable hardware H.264 encoder";
      Release();
      return WEBRTC_VIDEO_CODEC_ERROR;
    }
    sending_ = true;
    key_frame_request_ = true;
    failed_ = false;
    RTC_LOG(LS_INFO) << "FluxShare MF: " << name_ << " encoding " << width_
                     << "x" << height_ << " @" << fps_ << " fps, "
                     << bitrate_bps_ / 1000 << " kbps"
                     << (async_ ? "" : " (synchronous MFT)");
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t RegisterEncodeCompleteCallback(
      webrtc::EncodedImageCallback* callback) override {
    callback_ = callback;
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Release() override {
    DestroyMft();
    pending_.clear();
    param_sets_.clear();
    consecutive_drops_ = 0;
    if (mf_started_) {
      MFShutdown();
      mf_started_ = false;
    }
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Encode(
      const webrtc::VideoFrame& frame,
      const std::vector<webrtc::VideoFrameType>* frame_types) override {
    if (!mft_ || !callback_) {
      return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
    }
    if (failed_) {
      return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
    }
    if (frame_types && !frame_types->empty() &&
        (*frame_types)[0] == webrtc::VideoFrameType::kEmptyFrame) {
      return WEBRTC_VIDEO_CODEC_NO_OUTPUT;
    }
    if (!sending_) {
      return WEBRTC_VIDEO_CODEC_NO_OUTPUT;
    }
    EnsureCom();
    webrtc::scoped_refptr<webrtc::I420BufferInterface> i420 =
        frame.video_frame_buffer()->ToI420();
    if (!i420 || i420->width() < static_cast<int>(width_) ||
        i420->height() < static_cast<int>(height_)) {
      return WEBRTC_VIDEO_CODEC_ERROR;  // libwebrtc re-inits on size changes
    }
    if (frame_types && !frame_types->empty() &&
        (*frame_types)[0] == webrtc::VideoFrameType::kVideoFrameKey) {
      key_frame_request_ = true;
    }

    // Deliver what is ready and wait until the MFT takes input.
    if (async_ && !WaitForInput()) {
      if (failed_) {
        return Fail("waiting for input");
      }
      // The encoder is behind: skip this frame. A stalled MFT gives up.
      if (++consecutive_drops_ > 15) {
        return Fail("waiting for input (stalled)");
      }
      callback_->OnFrameDropped(frame.rtp_timestamp(), 0, true);
      return WEBRTC_VIDEO_CODEC_OK;
    }
    consecutive_drops_ = 0;

    ComPtr<IMFSample> sample = MakeSample(*i420, frame);
    if (!sample) {
      return Fail("creating the input sample");
    }
    if (key_frame_request_ && codec_api_) {
      SetCodecUint(codec_api_.Get(), CODECAPI_AVEncVideoForceKeyFrame, 1);
    }
    HRESULT hr = mft_->ProcessInput(input_id_, sample.Get(), 0);
    if (hr == MF_E_NOTACCEPTING) {
      callback_->OnFrameDropped(frame.rtp_timestamp(), 0, true);
      return WEBRTC_VIDEO_CODEC_OK;
    }
    if (FAILED(hr)) {
      return Fail("ProcessInput");
    }
    key_frame_request_ = false;
    LONGLONG time = 0;
    sample->GetSampleTime(&time);
    pending_.push_back({time, frame.rtp_timestamp(), frame.ntp_time_ms(),
                        frame.render_time_ms(), frame.rotation(),
                        frame.color_space()});
    if (pending_.size() > 64) {
      pending_.pop_front();
    }

    if (async_) {
      std::unique_lock<std::mutex> lock(events_->mu);
      --events_->need_input;
      // Hardware encoders finish a frame in a few ms; don't wait longer than
      // a frame interval (a late output goes out with the next frame).
      events_->cv.wait_for(lock, std::chrono::milliseconds(1000 / fps_),
                           [&] {
                             return events_->have_output > 0 ||
                                    events_->error;
                           });
    }
    if (!DrainOutput()) {
      return Fail("ProcessOutput");
    }
    return WEBRTC_VIDEO_CODEC_OK;
  }

  void SetRates(const RateControlParameters& parameters) override {
    const uint32_t bps = parameters.bitrate.get_sum_bps();
    if (bps == 0) {
      sending_ = false;
      return;
    }
    if (!sending_) {
      key_frame_request_ = true;
    }
    sending_ = true;
    if (parameters.framerate_fps >= 1.0) {
      fps_ = static_cast<uint32_t>(parameters.framerate_fps + 0.5);
    }
    if (bps != bitrate_bps_ && codec_api_) {
      EnsureCom();
      SetCodecUint(codec_api_.Get(), CODECAPI_AVEncCommonMeanBitRate, bps);
    }
    bitrate_bps_ = bps;
  }

  EncoderInfo GetEncoderInfo() const override {
    EncoderInfo info;
    info.supports_native_handle = false;
    info.implementation_name = "FluxShare Media Foundation";
    if (!name_.empty()) {
      info.implementation_name += " (" + name_ + ")";
    }
    info.scaling_settings = VideoEncoder::ScalingSettings::kOff;
    info.is_hardware_accelerated = true;
    info.supports_simulcast = false;
    info.requested_resolution_alignment = 2;
    info.preferred_pixel_formats = {webrtc::VideoFrameBuffer::Type::kI420};
    return info;
  }

 private:
  bool CreateMft() {
    IMFActivate** activates = nullptr;
    UINT32 count = 0;
    if (FAILED(EnumHardwareEncoders(&activates, &count))) {
      return false;
    }
    for (UINT32 i = 0; i < count; ++i) {
      if (!mft_ && !TryActivate(activates[i])) {
        DestroyMft();
      }
      activates[i]->Release();
    }
    CoTaskMemFree(activates);
    return mft_ != nullptr;
  }

  // Shuts the MFT down and waits until its event callback has stopped.
  void DestroyMft() {
    if (events_) {
      std::lock_guard<std::mutex> lock(events_->mu);
      events_->stopping = true;
    }
    if (mft_) {
      EnsureCom();
      ComPtr<IMFShutdown> shutdown;
      if (SUCCEEDED(mft_.As(&shutdown))) {
        shutdown->Shutdown();
      }
    }
    if (events_ && callback_started_) {
      // Shutdown completes the pending BeginGetEvent with an error; wait for
      // it so the callback never runs after MFShutdown.
      std::unique_lock<std::mutex> lock(events_->mu);
      events_->cv.wait_for(lock, std::chrono::milliseconds(500),
                           [&] { return events_->done; });
    }
    events_.reset();
    callback_started_ = false;
    codec_api_.Reset();
    mft_.Reset();
    if (activate_) {
      activate_->ShutdownObject();
      activate_.Reset();
    }
  }

  bool TryActivate(IMFActivate* activate) {
    activate_ = activate;
    name_.clear();
    WCHAR* friendly = nullptr;
    UINT32 len = 0;
    if (SUCCEEDED(activate->GetAllocatedString(MFT_FRIENDLY_NAME_Attribute,
                                               &friendly, &len))) {
      for (UINT32 i = 0; i < len; ++i) {
        name_ += friendly[i] < 128 ? static_cast<char>(friendly[i]) : '?';
      }
      CoTaskMemFree(friendly);
    }
    if (FAILED(activate->ActivateObject(IID_PPV_ARGS(&mft_)))) {
      return false;
    }
    ComPtr<IMFAttributes> attributes;
    if (FAILED(mft_->GetAttributes(&attributes))) {
      return false;
    }
    UINT32 async = 0;
    attributes->GetUINT32(MF_TRANSFORM_ASYNC, &async);
    async_ = async != 0;
    if (async_ &&
        FAILED(attributes->SetUINT32(MF_TRANSFORM_ASYNC_UNLOCK, TRUE))) {
      return false;
    }
    attributes->SetUINT32(MF_LOW_LATENCY, TRUE);

    DWORD in_id = 0, out_id = 0;
    if (SUCCEEDED(mft_->GetStreamIDs(1, &in_id, 1, &out_id))) {
      input_id_ = in_id;
      output_id_ = out_id;
    } else {
      input_id_ = output_id_ = 0;
    }

    mft_.As(&codec_api_);
    if (codec_api_) {
      // Before the media types: some MFTs only read these at SetOutputType.
      SetCodecBool(codec_api_.Get(), CODECAPI_AVLowLatencyMode, true);
      SetCodecUint(codec_api_.Get(), CODECAPI_AVEncCommonRateControlMode,
                   eAVEncCommonRateControlMode_CBR);
      SetCodecUint(codec_api_.Get(), CODECAPI_AVEncMPVDefaultBPictureCount, 0);
      // Keyframes come on request (new viewer, loss); this is only a backstop.
      SetCodecUint(codec_api_.Get(), CODECAPI_AVEncMPVGOPSize, fps_ * 60);
    }
    if (!SetOutputType() || !SetInputType()) {
      return false;
    }
    if (codec_api_) {
      SetCodecUint(codec_api_.Get(), CODECAPI_AVEncCommonMeanBitRate,
                   bitrate_bps_);
    }
    if (!ReadOutputStreamInfo()) {
      return false;
    }

    if (async_) {
      ComPtr<IMFMediaEventGenerator> generator;
      if (FAILED(mft_.As(&generator))) {
        return false;
      }
      events_ = std::make_shared<MftEvents>();
      auto* callback = new EventCallback(generator, events_);
      callback_started_ = callback->Start();
      callback->Release();
      if (!callback_started_) {
        return false;
      }
    }
    if (FAILED(mft_->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)) ||
        FAILED(mft_->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0))) {
      return false;
    }
    return true;
  }

  bool SetOutputType() {
    for (UINT32 profile : {static_cast<UINT32>(eAVEncH264VProfile_ConstrainedBase),
                           static_cast<UINT32>(eAVEncH264VProfile_Base)}) {
      ComPtr<IMFMediaType> type;
      if (FAILED(MFCreateMediaType(&type))) {
        return false;
      }
      type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
      type->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_H264);
      type->SetUINT32(MF_MT_AVG_BITRATE, bitrate_bps_);
      type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
      type->SetUINT32(MF_MT_MPEG2_PROFILE, profile);
      MFSetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, width_, height_);
      MFSetAttributeRatio(type.Get(), MF_MT_FRAME_RATE, fps_, 1);
      MFSetAttributeRatio(type.Get(), MF_MT_PIXEL_ASPECT_RATIO, 1, 1);
      if (SUCCEEDED(mft_->SetOutputType(output_id_, type.Get(), 0))) {
        ReadSequenceHeader();
        return true;
      }
    }
    return false;
  }

  bool SetInputType() {
    ComPtr<IMFMediaType> type;
    for (DWORD i = 0;; ++i) {
      ComPtr<IMFMediaType> available;
      if (FAILED(mft_->GetInputAvailableType(input_id_, i, &available))) {
        break;
      }
      GUID subtype = {};
      if (SUCCEEDED(available->GetGUID(MF_MT_SUBTYPE, &subtype)) &&
          subtype == MFVideoFormat_NV12) {
        type = available;
        break;
      }
    }
    if (!type) {
      if (FAILED(MFCreateMediaType(&type))) {
        return false;
      }
      type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
      type->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_NV12);
    }
    type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
    MFSetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, width_, height_);
    MFSetAttributeRatio(type.Get(), MF_MT_FRAME_RATE, fps_, 1);
    MFSetAttributeRatio(type.Get(), MF_MT_PIXEL_ASPECT_RATIO, 1, 1);
    type->SetUINT32(MF_MT_DEFAULT_STRIDE, width_);
    return SUCCEEDED(mft_->SetInputType(input_id_, type.Get(), 0));
  }

  bool ReadOutputStreamInfo() {
    MFT_OUTPUT_STREAM_INFO info = {};
    if (FAILED(mft_->GetOutputStreamInfo(output_id_, &info))) {
      return false;
    }
    mft_allocates_ = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES |
                                     MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES);
    output_size_ = info.cbSize ? info.cbSize : width_ * height_ * 3 / 2;
    return true;
  }

  // SPS/PPS from the output type, used when an IDR comes without them.
  void ReadSequenceHeader() {
    ComPtr<IMFMediaType> type;
    if (FAILED(mft_->GetOutputCurrentType(output_id_, &type))) {
      return;
    }
    UINT32 size = 0;
    if (FAILED(type->GetBlobSize(MF_MT_MPEG_SEQUENCE_HEADER, &size)) ||
        size == 0) {
      return;
    }
    std::vector<uint8_t> header(size);
    if (SUCCEEDED(type->GetBlob(MF_MT_MPEG_SEQUENCE_HEADER, header.data(),
                                size, nullptr))) {
      param_sets_ = std::move(header);
    }
  }

  // Waits (bounded) for METransformNeedInput, delivering outputs meanwhile.
  bool WaitForInput() {
    const auto deadline =
        std::chrono::steady_clock::now() + std::chrono::milliseconds(200);
    for (;;) {
      bool output = false;
      {
        std::unique_lock<std::mutex> lock(events_->mu);
        events_->cv.wait_until(lock, deadline, [&] {
          return events_->need_input > 0 || events_->have_output > 0 ||
                 events_->error;
        });
        if (events_->error) {
          failed_ = true;
          return false;
        }
        output = events_->have_output > 0;
        if (!output) {
          return events_->need_input > 0;
        }
      }
      if (!DrainOutput()) {
        failed_ = true;
        return false;
      }
    }
  }

  // Pulls every announced (async) or available (sync) output.
  bool DrainOutput() {
    for (;;) {
      if (async_) {
        std::lock_guard<std::mutex> lock(events_->mu);
        if (events_->error) {
          return false;
        }
        if (events_->have_output <= 0) {
          return true;
        }
        --events_->have_output;
      }
      bool got = false;
      if (!ProcessOneOutput(&got)) {
        return false;
      }
      if (!async_ && !got) {
        return true;
      }
    }
  }

  bool ProcessOneOutput(bool* got) {
    *got = false;
    MFT_OUTPUT_DATA_BUFFER out = {};
    out.dwStreamID = output_id_;
    ComPtr<IMFSample> own;
    if (!mft_allocates_) {
      ComPtr<IMFMediaBuffer> buffer;
      if (FAILED(MFCreateMemoryBuffer(output_size_, &buffer)) ||
          FAILED(MFCreateSample(&own)) || FAILED(own->AddBuffer(buffer.Get()))) {
        return false;
      }
      out.pSample = own.Get();
    }
    DWORD status = 0;
    HRESULT hr = mft_->ProcessOutput(0, 1, &out, &status);
    if (out.pEvents) {
      out.pEvents->Release();
    }
    ComPtr<IMFSample> sample;
    if (mft_allocates_) {
      sample.Attach(out.pSample);
    } else {
      sample = own;
    }
    if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) {
      return true;
    }
    if (hr == MF_E_TRANSFORM_STREAM_CHANGE) {
      ComPtr<IMFMediaType> type;
      if (FAILED(mft_->GetOutputAvailableType(output_id_, 0, &type)) ||
          FAILED(mft_->SetOutputType(output_id_, type.Get(), 0))) {
        return false;
      }
      ReadSequenceHeader();
      return ReadOutputStreamInfo();
    }
    if (FAILED(hr) || !sample) {
      return false;
    }
    *got = true;
    ComPtr<IMFMediaBuffer> buffer;
    if (FAILED(sample->ConvertToContiguousBuffer(&buffer))) {
      return false;
    }
    BYTE* data = nullptr;
    DWORD length = 0;
    if (FAILED(buffer->Lock(&data, nullptr, &length))) {
      return false;
    }
    LONGLONG time = 0;
    sample->GetSampleTime(&time);
    Deliver(data, length, time);
    buffer->Unlock();
    return true;
  }

  void Deliver(const uint8_t* data, size_t size, LONGLONG time) {
    if (size == 0) {
      return;
    }
    // Match the input frame by sample time: older entries were dropped by the
    // MFT. Outputs come in input order (no B-frames), so an encoder that
    // rewrites sample times still gets the oldest pending frame.
    if (pending_.empty()) {
      return;
    }
    while (pending_.size() > 1 && pending_.front().sample_time < time) {
      pending_.pop_front();
    }
    const PendingFrame meta = pending_.front();
    pending_.pop_front();

    bool key = false, has_sps = false;
    const std::span<const uint8_t> view(data, size);
    std::vector<webrtc::H264::NaluIndex> nalus =
        webrtc::H264::FindNaluIndices(view);
    std::vector<uint8_t> params;
    for (const auto& nalu : nalus) {
      const auto type =
          webrtc::H264::ParseNaluType(data[nalu.payload_start_offset]);
      if (type == webrtc::H264::kIdr) {
        key = true;
      } else if (type == webrtc::H264::kSps || type == webrtc::H264::kPps) {
        has_sps = has_sps || type == webrtc::H264::kSps;
        params.insert(params.end(), data + nalu.start_offset,
                      data + nalu.payload_start_offset + nalu.payload_size);
      }
    }
    if (has_sps) {
      param_sets_ = std::move(params);
    }
    webrtc::scoped_refptr<webrtc::EncodedImageBuffer> encoded;
    if (key && !has_sps && !param_sets_.empty()) {
      encoded = webrtc::EncodedImageBuffer::Create(param_sets_.size() + size);
      std::memcpy(encoded->data(), param_sets_.data(), param_sets_.size());
      std::memcpy(encoded->data() + param_sets_.size(), data, size);
    } else {
      encoded = webrtc::EncodedImageBuffer::Create(data, size);
    }

    webrtc::EncodedImage image;
    image.SetEncodedData(encoded);
    image._encodedWidth = width_;
    image._encodedHeight = height_;
    image.SetRtpTimestamp(meta.rtp_timestamp);
    image.SetSimulcastIndex(0);
    image.ntp_time_ms_ = meta.ntp_time_ms;
    image.capture_time_ms_ = meta.render_time_ms;
    image.rotation_ = meta.rotation;
    image.content_type_ = webrtc::VideoContentType::UNSPECIFIED;
    image.timing_.flags = webrtc::VideoSendTiming::kInvalid;
    image._frameType = key ? webrtc::VideoFrameType::kVideoFrameKey
                           : webrtc::VideoFrameType::kVideoFrameDelta;
    image.SetColorSpace(meta.color_space);
    parser_.ParseBitstream(image);
    image.qp_ = parser_.GetLastSliceQp().value_or(-1);

    webrtc::CodecSpecificInfo info;
    info.codecType = webrtc::kVideoCodecH264;
    info.codecSpecific.H264.packetization_mode =
        webrtc::H264PacketizationMode::NonInterleaved;
    info.codecSpecific.H264.idr_frame = key;
    callback_->OnEncodedImage(image, &info);
  }

  ComPtr<IMFSample> MakeSample(const webrtc::I420BufferInterface& i420,
                               const webrtc::VideoFrame& frame) {
    const DWORD size = width_ * height_ * 3 / 2;
    ComPtr<IMFMediaBuffer> buffer;
    if (FAILED(MFCreateMemoryBuffer(size, &buffer))) {
      return nullptr;
    }
    BYTE* dst = nullptr;
    if (FAILED(buffer->Lock(&dst, nullptr, nullptr))) {
      return nullptr;
    }
    libyuv::I420ToNV12(i420.DataY(), i420.StrideY(), i420.DataU(),
                       i420.StrideU(), i420.DataV(), i420.StrideV(), dst,
                       width_, dst + width_ * height_, width_, width_,
                       height_);
    buffer->Unlock();
    buffer->SetCurrentLength(size);
    ComPtr<IMFSample> sample;
    if (FAILED(MFCreateSample(&sample)) ||
        FAILED(sample->AddBuffer(buffer.Get()))) {
      return nullptr;
    }
    // 100 ns units, strictly increasing (matches outputs to inputs).
    LONGLONG time = frame.timestamp_us() * 10;
    if (time <= last_time_) {
      time = last_time_ + 1;
    }
    last_time_ = time;
    sample->SetSampleTime(time);
    sample->SetSampleDuration(10'000'000 / fps_);
    return sample;
  }

  int32_t Fail(const char* what) {
    RTC_LOG(LS_WARNING) << "FluxShare MF: " << what
                        << " failed, falling back to software encoding";
    failed_ = true;
    return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
  }

  webrtc::EncodedImageCallback* callback_ = nullptr;
  ComPtr<IMFActivate> activate_;
  ComPtr<IMFTransform> mft_;
  ComPtr<ICodecAPI> codec_api_;
  std::shared_ptr<MftEvents> events_;
  bool callback_started_ = false;
  bool mf_started_ = false;
  bool async_ = false;
  bool mft_allocates_ = false;
  bool sending_ = false;
  bool key_frame_request_ = false;
  bool failed_ = false;
  DWORD input_id_ = 0;
  DWORD output_id_ = 0;
  DWORD output_size_ = 0;
  uint32_t width_ = 0;
  uint32_t height_ = 0;
  uint32_t fps_ = 30;
  uint32_t bitrate_bps_ = 0;
  int consecutive_drops_ = 0;
  LONGLONG last_time_ = -1;
  std::string name_;
  std::deque<PendingFrame> pending_;
  std::vector<uint8_t> param_sets_;  // Annex B SPS + PPS
  webrtc::H264BitstreamParser parser_;
};

}  // namespace

bool FluxMfH264EncoderAvailable() {
  static const bool available = [] {
    EnsureCom();
    if (FAILED(MFStartup(MF_VERSION, MFSTARTUP_LITE))) {
      return false;
    }
    IMFActivate** activates = nullptr;
    UINT32 count = 0;
    if (FAILED(EnumHardwareEncoders(&activates, &count))) {
      count = 0;
    }
    for (UINT32 i = 0; i < count; ++i) {
      activates[i]->Release();
    }
    CoTaskMemFree(activates);
    MFShutdown();
    RTC_LOG(LS_INFO) << "FluxShare MF: " << count
                     << " hardware H.264 encoder(s)";
    return count > 0;
  }();
  return available;
}

std::unique_ptr<webrtc::VideoEncoder> CreateFluxMfH264Encoder() {
  return std::make_unique<FluxMfH264Encoder>();
}

}  // namespace livekit_ffi

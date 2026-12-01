# Hardware video decoding: memory research and implementation

Goal: an optional "Hardware video decoding" setting, off by default, on Linux and Windows.
It should add as little RAM as possible, and only while a stream is being watched with the
setting on.

Status (2026-11-29):
- **Linux:** NVDEC, implemented and measured.
- **Windows:** Media Foundation with D3D11/DXVA, implemented. It works end to end under Wine,
  but it has **not been run on real Windows** yet (see the last section).

## 1. What we decode: codecs from official streamers

- Official clients choose `av1 > h265 > h264 > vp9 > vp8`, limited to codecs they can encode
  and every viewer can decode (docs/protocol-voice-screenshare.md §3.2, §4.1).
- We advertise decode support for **H.264 and VP8 only** (`crates/media/src/codec.rs`).
  Fluxer's AV1 E2EE format is custom, and H.265/VP9 are unverified.
- So an official Chromium/Electron streamer sends **H.264** to us whenever it can encode it,
  and falls back to VP8 otherwise.
- FluxShare streamers send VP8 by default (`Encoder::Auto`: VP8 up to 720p, GPU H.264 above: NVENC on Linux, Media Foundation on Windows).
- **No change to codec negotiation is needed for hardware decoding:**
  - Linux NVDEC decodes both codecs.
  - On Windows, VP8 simply stays software-decoded. Windows has no in-box VP8 decoder MFT; the
    Store "VP9 Video Extensions" only add VP9.
  - Preferring H.264 more strongly is not something a viewer controls. The publisher already
    ranks H.264 above VP8.
- NVDEC VP8 hardware support:
  - Second-generation Maxwell and later.
  - Only selected Pascal chips.
  - Not Kepler or first-generation Maxwell.
  - Sources: [NVDEC Application Note](https://docs.nvidia.com/video-technologies/video-codec-sdk/11.1/pdf/NVDEC_Application_Note.pdf),
    [Video Codec SDK page](https://developer.nvidia.com/nvidia-video-codec-Sdk),
    [GPU support matrix](https://developer.nvidia.com/video-encode-and-decode-gpu-support-matrix-new).
- On this RTX 4070 (Ada), `cuvidGetDecoderCaps` reports:
  - H.264 and VP8: up to 4096x4096.
  - VP9, AV1 and HEVC: up to 8192x8192.
- Our decoder checks these caps at runtime. A stream the GPU cannot decode falls back to
  software (tested with a 4608x2592 VP8 stream, see §4).

## 2. Linux options, measured

Setup: RTX 4070, driver 595.112.07, Debian 13, kernel 6.12. Each step was measured in a small
C program (`dlopen libcuda` → `cuInit` → context → `cuvidCreateDecoder` → destroy), plus
ffmpeg for the Vulkan comparison. The scratch sources are not in the repo.

**Important when reading memory numbers:**
- The NVIDIA driver maps system memory into the process with `VM_PFNMAP`-style mappings.
- The kernel counts those pages in `VmRSS` (as `RssShmem`), so `top`/`htop` show them.
- `smaps`/PSS cannot see them at all.
- So we give both numbers. VmRSS is closer to the real cost.

### 2.1 CUDA context (needed by NVDEC, and by nvidia-vaapi-driver)

| step | VmRSS | of which shmem | smaps Rss | PSS |
|---|---|---|---|---|
| start | 1.5 | 0 | 1.5 | 0.1 |
| `dlopen libcuda.so.1` | 4.8 | 0 | 4.8 | 3.0 |
| `cuInit(0)` | 26.9 | 18.7 | 8.2 | 6.3 |
| context, defaults | **172.0** | 87.3 | 92.8 | 90.8 |
| context, `CUDA_DEVICE_MAX_CONNECTIONS=1` | **91.3** | 47.2 | 52.1 | 50.2 |
| … + `CUDA_SCALE_LAUNCH_QUEUES=0.25x` | **87.2** | 45.2 | 50.0 | 48.1 |
| context destroyed (+`malloc_trim`) | 32.7 | 18.7 | 14.1 | 12.1 |

All values are MB.

**What helps:**
- **`CUDA_DEVICE_MAX_CONNECTIONS=1`** saves ~80 MB VmRSS (~40 MB PSS) per context.
  - It sets the number of host→device hardware work queues (default 8, range 1-32;
    [CUDA env vars](https://docs.nvidia.com/cuda/cuda-programming-guide/05-appendices/environment-variables.html)).
  - Each queue has its own pinned push buffer.
  - NVDEC/NVENC need only one, because we never run concurrent kernels.
- **`CUDA_SCALE_LAUNCH_QUEUES=0.25x`** saves ~4 MB more. It shrinks the pending-launch queue,
  which we hardly use.
- Both are set by `media::tune_allocator()` at startup (unless the user already set them). They
  must be set before `cuInit`, and setting the environment is only safe before threads exist.

**What does nothing measurable** (each was ±0.1 MB):
- `CUDA_MODULE_LOADING=LAZY` or `EAGER`. It only affects CUDA *modules* (kernels), and the
  driver API with NVDEC loads none.
- `CUDA_CACHE_DISABLE`, `CUDA_FORCE_PTX_JIT=0`, `CUDA_DISABLE_PERF_BOOST`.
- `cuCtxCreate` flags.
- Primary context (`cuDevicePrimaryCtxRetain`) vs our own context: same size. We keep our own
  context, ref-counted by the existing `CudaContext` (shared with NVENC if both run).

**Context flag `CU_CTX_SCHED_BLOCKING_SYNC`:**
- No memory effect, but less CPU.
- With the default `AUTO` policy, the thread waiting in `cuvidMapVideoFrame` spins. The 1080p60
  decoder thread went 7.5 % → 4.4 % of a core with the flag.
- Now set in `cuda_context.cpp`, which also affects NVENC.

**Transient peaks:**
- `VmHWM` reaches ~133 MB during `cuInit`, context and decoder creation even with the tuned
  environment.
- The steady state is lower. This is driver behaviour.

**Cannot be undone in-process:**
- `cuInit` leaves ~19 MB of driver shmem.
- libcuda's ~10 MB of code pages stay too (the library is never unloaded).
- So after the first hardware-decoded watch, the process stays ~29 MB VmRSS (~10 MB PSS) above
  where it started, until FluxShare restarts. This matches the existing NVENC note in
  crates/media/README.md.
- The only way around it would be decoding in a child process. That needs a frame transport
  and is not worth it at this size.

### 2.2 NVDEC decoder

All rows use `CUDA_DEVICE_MAX_CONNECTIONS=1`. "Added on top of the context":

| | VmRSS | PSS |
|---|---|---|
| H.264 or VP8 1280x720 | +21 | +13 |
| H.264 or VP8 1920x1080 | +39 | +22 |

- `ulNumDecodeSurfaces` (4, 8, 12 or 20) and `ulNumOutputSurfaces` (1, 2 or 8) change host
  RAM by less than 0.5 MB. Those surfaces live in VRAM. The host part is per-session driver
  state that scales with the frame size.
- `ulCreationFlags` (default, CUDA, DXVA, CUVID) makes no difference.
- We still use the minimum (`min_num_decode_surfaces`, one output surface), because it saves
  VRAM.
- **Using cuvid without the parser:**
  - NVDEC needs `CUVIDPICPARAMS`, i.e. a full H.264/VP8 slice-header parser.
  - libnvcuvid's parser costs ~0.4 MB (its code pages).
  - Writing our own parser would be thousands of lines for no RAM gain. We use the parser.

### 2.3 VA-API

- **Intel/AMD (iHD/radeonsi):**
  - Native, no CUDA, so likely much lighter (a DRM fd plus the Mesa or iHD driver).
  - But VA-API decoding needs the client to fill `VAPictureParameterBuffer*`/slice parameters,
    i.e. its own bitstream parser. libwebrtc only has a VA-API *encoder*.
  - The prebuilt libwebrtc's FFmpeg is built without hwaccels.
  - So VA-API decoding means writing H.264 and VP8 parsers plus the VA-API glue (several
    thousand lines). Not done. This machine has no Intel/AMD GPU to test on either.
- **NVIDIA via nvidia-vaapi-driver:**
  - It wraps NVDEC, so it creates the same CUDA context ("because nvdec requires CUDA, it
    kicks in, and can't be prevented"), then adds its own copies into Vulkan/EGL images
    ([author's note](https://forums.developer.nvidia.com/t/nvidia-va-api-implementation-v0-0-1-release/199437),
    [Arch Wiki](https://wiki.archlinux.org/title/VA-API)).
  - Strictly heavier than using NVDEC directly. It is also not installed by default.

### 2.4 Vulkan Video

ffmpeg 1080p60 H.264 file, decoded to `-f null`, 1 thread, peak RSS:

| | peak RSS |
|---|---|
| software | 79 MB |
| `-hwaccel cuda` (tuned env) | 207 MB |
| `-hwaccel cuda` (default env) | 291 MB |
| `-hwaccel vulkan` | 417-423 MB |

- On NVIDIA, the Vulkan driver (shader compiler, `libnvidia-glvkspirv`, device memory heaps)
  costs ~2x the CUDA path.
- The decode itself still runs on NVDEC.
- Vulkan Video has no VP8 profile at all.
- Rejected.

## 3. Windows: Media Foundation with D3D11/DXVA

- **Path:** Microsoft's H.264 decoder MFT (`CLSID_MSH264DecoderMFT`), checked for
  `MF_SA_D3D11_AWARE`. It is given an `IMFDXGIDeviceManager` on our own
  `D3D11_CREATE_DEVICE_VIDEO_SUPPORT` device via `MFT_MESSAGE_SET_D3D_MANAGER`, with
  `MF_LOW_LATENCY` and NV12 output
  ([Supporting D3D11 video decoding in MF](https://learn.microsoft.com/en-us/windows/win32/medfound/supporting-direct3d-11-video-decoding-in-media-foundation),
  [MF_SA_D3D11_AWARE](https://learn.microsoft.com/en-us/windows/win32/medfound/mf-sa-d3d11-aware),
  [H.264 Video Decoder](https://learn.microsoft.com/en-us/windows/win32/medfound/h-264-video-decoder):
  Baseline/Main/High up to level 5.1).
- **Copy-back vs keeping frames on the GPU:**
  - The UI is Slint's software renderer, and it needs CPU pixels.
  - So each decoded subresource is copied into one reused `D3D11_USAGE_STAGING` texture
    (`CopySubresourceRegion` + `Map`), then converted NV12 → I420 into a pooled buffer.
  - Cost: one staging texture (1.4 MB at 720p, 3.1 MB at 1080p) plus the I420 pool.
  - Keeping frames on the GPU would only pay off with a GPU renderer.
- **Memory:**
  - The D3D11 device, the DXVA decoder and the MFT's surface pool (in VRAM on discrete GPUs;
    shared memory on iGPUs).
  - **Not measured (no Windows run).**
  - Expect it to be lighter than CUDA. There is no CUDA context, and on NVIDIA DXVA uses the
    display driver's D3D path.
- **Behaviour:**
  - If DXVA cannot handle a stream, the MS decoder itself reverts to software (per the MF docs).
    That still works, just without the saving.
  - Any MF error makes our decoder ask libwebrtc for its software fallback.
- Only H.264 goes to MF, because there is no in-box VP8 MFT.

## 4. Implementation

### vendor/webrtc-sys (each change marked `FluxShare`)

- `src/video_decoder_factory.cpp`:
  - `g_hwdec_on` (set via `fluxshare_hwdec_set`).
  - When the flag is on, `Create()` returns
    `CreateVideoDecoderSoftwareFallbackWrapper(sw, hw)` for H.264/VP8 (Linux) or H.264
    (Windows).
  - The flag is read only when a decoder is created, i.e. when a watch subscribes.
  - Off = one atomic load. CUDA/D3D are never touched.
- `src/nvidia/fluxshare_nvdec.cpp`, our own minimal NVDEC decoder (the vendored
  `NvDecoder`/`h264_decoder_impl` were unsuitable). Ours:
  - **never throws**: libwebrtc is `-fno-exceptions`, and NvDecoder throws through
    libnvcuvid's C callbacks;
  - feeds whole frames with `CUVID_PKT_ENDOFPICTURE` (the old impl re-fed the same frame in a
    `while (n == 0)` loop);
  - takes a `CudaContext` reference in `Configure()` and drops it in `Release()`/destructor,
    then calls `malloc_trim(0)`;
  - checks `libcuda.so.1`/`libnvcuvid.so.1` load first, because the lazy-load stubs `abort()`
    if a library is missing;
  - uses minimum surfaces;
  - copies luma straight into the I420 buffer and chroma via a small staging buffer
    (`SplitUVPlane`).
  - Any error → `WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE`, and libwebrtc switches to
    libvpx/FFmpeg.
- `src/nvidia/cuda_context.cpp`: `CU_CTX_SCHED_BLOCKING_SYNC`.
- `src/windows/fluxshare_mf_decoder.cpp`: the MF decoder from §3.
  - It maps output frames back to RTP timestamps through a FIFO, because Wine's MFT rewrites
    sample times and libwebrtc drops frames with unknown timestamps.
  - It also needs `mfplat`/`mfuuid`, added in `build.rs`.

### crates/media

- `hw_decode_available()`:
  - Linux: NVDEC compiled in and `/proc/driver/nvidia/version` present. Nothing is loaded.
  - Windows: always.
- `set_hw_decode(bool)`.
- `WatchHandle::video_decoder()`: the decoder name from the WebRTC stats, e.g.
  `"FluxShare NVDEC"`, or `"libvpx (fallback from: FluxShare NVDEC)"`.
- `tune_allocator()` sets the two CUDA variables.
- loopback example: `--hwdec`. It prints the decoder in use and VmRSS 3 s after the watch ended.

### app

- Settings checkbox "Hardware video decoding" with a one-line pros/cons note (EN + pt-BR).
- Saved as `hw_decode=true` in the settings file.
- Applied at startup and on toggle.
- Applies to the next stream opened.

## 5. Results (loopback, release, separate pub/sub processes, E2EE on, watched at 960x540)

Notes on the setup:
- CPU is % of one core for the whole watcher process over 10 s. The machine was shared, so
  allow ±2 points.
- "decoder thread" = `VideoDecoderQueue`.
- The test pattern is cheap to decode. Real screen content costs the software decoder more
  (the app review measured 16 % of a core), so the CPU saving in real use is larger.

| stream | decode | PSS | VmRSS | CPU (decoder thread) | VmRSS 3 s after the watch |
|---|---|---|---|---|---|
| 720p30 H.264 | software (FFmpeg) | 21.8 | 32.2 | 6.5 % (1.9 %) | 26 |
| 720p30 H.264 | NVDEC | 82.1 | 139.6 | 6.1 % (1.0 %) | 54 |
| 720p30 VP8 | software (libvpx) | 26.8 | 37.7 | 8.9 % (4.2 %) | 25 |
| 720p30 VP8 | NVDEC | 82.3 | 140.2 | 6.1 % (1.0 %) | 55 |
| 1080p60 H.264 (OpenH264) | software | 26.6 | 37.1 | 16.1 % (8.2 %) | 25 |
| 1080p60 H.264 (OpenH264) | NVDEC | 93.1 | 159.6 | 12.8 % (3.6 %) | 55 |
| 1080p60 H.264 (NVENC) | software | 38.4 | 48.9 | 28.3 % (13.1 %) | 25 |
| 1080p60 H.264 (NVENC) | NVDEC | 95.3 | 147.6 | 20.3 % (5.6 %) | 36 |

Memory values are MB.

- **While watching:**
  - NVDEC adds ~+60-67 MB PSS and ~+100-120 MB VmRSS.
  - It saves 55-75 % of the decode thread's CPU: 2-8 points of a core here, more on real
    content.
- **Setting off:** connected idle 18.6-18.8 MB VmRSS / 15.9 MB PSS. That is the same as before
  the change (18.7-18.8 / 15.9-16.0 MB).
- **After a hardware watch:** +29 MB VmRSS stays (`cuInit` state + libcuda pages, see §2.1).
  Later hardware watches reuse it and add nothing more.
- **Fallback:** a 4608x2592 VP8 stream (over the 4096 limit) switched to
  `libvpx (fallback from: FluxShare NVDEC)` and kept playing.
- **Side effect for NVENC shares:** publisher peak 1080p60 went from 257 to 179 MB VmRSS, thanks
  to the CUDA environment variables. The NVIDIA encoder's "about 170 MB" settings note is now
  pessimistic.
- **Windows** (Wine 10, `cargo xwin build` loopback.exe as watcher):
  - `FluxShare Media Foundation` decoded 720p30 and 1080p30 H.264 with 100 % correct colours
    at 30 fps.
  - VP8 stayed on libvpx.
  - Wine's MFT is a GStreamer software decoder, so this validates the code path only, not DXVA
    or memory.

**Recommendation:**
- Keep it **off by default**.
- It is worth turning on for long 1080p60 watching on a busy or weak CPU with an NVIDIA GPU.
- For RAM-first users, the ~100 MB (VmRSS) cost while watching, plus ~29 MB that stays
  afterwards, outweighs a few points of CPU.

## 6. Left to do

- **Windows, on real hardware:** run `loopback.exe sub --hwdec` against a Linux
  `loopback pub --encoder h264` (or watch an official client's stream in the app with the
  setting on). Check:
  - the decoder name is `FluxShare Media Foundation`, not `… (fallback from: …)`;
  - colours and frame rate;
  - private bytes with the setting on vs off, at 720p30 and 1080p60;
  - that private bytes drop back after the watch ends.
  - Also try an Intel iGPU, where DXVA surfaces live in shared RAM.
- **VA-API for Intel/AMD on Linux:** needs our own H.264/VP8 bitstream parsing, see §2.3.

# FluxShare docs

Technical notes written while building FluxShare. Most are dated research or review snapshots: they
explain why the code looks the way it does, but line numbers, versions and measurements may be out
of date. For how the code is organized today, start with [`../ARCHITECTURE.md`](../ARCHITECTURE.md).

## Fluxer protocol

Worked out from the public Fluxer source (<https://github.com/fluxerapp/fluxer>) and checked against
the live service.

- [protocol-auth-gateway.md](protocol-auth-gateway.md): discovery, login (browser, password, ALTCHA, MFA), gateway, voice join.
- [protocol-voice-screenshare.md](protocol-voice-screenshare.md): LiveKit connection, E2EE, publishing and watching streams, codecs, audio.

## Design and research

- [stack.md](stack.md): the original choice of crates (LiveKit, Slint, PipeWire, ...) and memory measurements.
- [gpu-decoding.md](gpu-decoding.md): hardware video decoding (NVDEC, Media Foundation).
- [official-app-perf.md](official-app-perf.md): why the official app streams smoothly and what FluxShare copied.
- [window-audio-detection.md](window-audio-detection.md): finding which app owns a shared window on GNOME Wayland.
- [black-artifacts.md](black-artifacts.md): black blocks in shares on GNOME + NVIDIA, and the workaround.

## Performance reviews (2026-11-28)

- [reviews/perf-app.md](reviews/perf-app.md): app and `fluxer-api`.
- [reviews/perf-capture-linux.md](reviews/perf-capture-linux.md): Linux capture.
- [reviews/perf-media.md](reviews/perf-media.md): media (LiveKit, encode/decode, playback).
- [reviews/perf-windows.md](reviews/perf-windows.md): Windows capture and playback.

The tutorial screenshots used by the main README are in [`tutorial/`](tutorial/).

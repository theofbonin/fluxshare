# Fluxer voice and screen share protocol (from VOICE_SERVER_UPDATE onwards)

Scope: everything after the gateway hands us a voice grant. That means connecting to LiveKit, E2EE, publishing and watching screen shares (video plus app audio), the extra data-channel protocols, P2P mesh, and the desktop native helpers.
Source tree: the Fluxer monorepo, <https://github.com/fluxerapp/fluxer> (all paths below are relative to it). LiveKit Rust SDK versions checked: `livekit 0.12.1`, `libwebrtc 0.4.2`, `webrtc-sys 0.3.55`, `livekit-signaling 0.3.0` (crates.io, Nov 2026).

> TL;DR: Fluxer runs a **plain LiveKit server** (docs: `fluxer_docs/src/content/docs/operator/voice-servers.mdx`, `livekit/livekit-server:v1.12.0`) and a **vendored livekit-client 2.22.3** with **no signalling or protocol changes**. An unmodified LiveKit Rust SDK can join, publish and subscribe. Interop depends on matching:
> - E2EE settings (string key, PBKDF2, shared key, legacy `e2ee` field, so no data-channel encryption)
> - the gateway voice-state flags (`self_stream`, `viewer_stream_keys`, `e2ee_capable`)
> - codec choice (VP8 or H.264 only, never AV1, H.265 or VP9 when E2EE is on)
> - optionally, the two Fluxer JSON data-channel protocols.

---

## 0. Inputs (VOICE_SERVER_UPDATE)

`fluxer_app/src/features/voice/events/VoiceServerUpdate.ts`, docs `fluxer_docs/src/content/docs/gateway/events.md` (~L867) and `fluxer_docs/src/content/docs/voice/index.md`.

| Field | Meaning |
|---|---|
| `token` | LiveKit access JWT, valid **600 s**. It grants mic publishing with SPEAK, camera and screen publishing with STREAM, and subscribing. |
| `endpoint` | LiveKit URL, used **verbatim** as the `room.connect(url)` argument. Examples: `wss://voice.example.com`, or `ws://localhost:8088/livekit` in dev (`config/env/development.env:58`). It can contain a path prefix. |
| `connection_id` | Our voice connection. The LiveKit identity is `user_{user_id}_{connection_id}` and the room is `guild_{gid}_channel_{cid}` or `dm_channel_{cid}` (voice docs). |
| `e2ee_key` | Optional. 32 random bytes as **base64url without padding** (43 chars), made by the gateway per channel (`fluxer_gateway/src/fluxer_gateway/voice/e2ee.gleam` `new_key`). |
| `p2p: true` + `ice_servers` | Mesh grant. It has no endpoint, token or key (see §6). |

A new grant arrives on join, channel move or region change; reconnect to the new `endpoint` each time (the app hot-swaps rooms in `VoiceEngineV2AppConnectionHostAdapter.ts` `handleRegionHotSwapAsync`). Changing `self_mute`, `self_video`, `self_stream` or `viewer_stream_keys` does **not** issue a new grant.

## 1. Connecting to LiveKit

Code: `fluxer_app/src/features/voice/engine/v2/VoiceEngineV2AppConnectionHostAdapter.ts` (`createRoomOptions` ~L160, connect ~L516-640).

- **URL:** `room.connect(endpoint, token, {autoSubscribe: false})`. The SDK appends `/rtc/v1` (single-PC mode, the default `singlePeerConnection: true` in `pkgs/livekit-client/src/room/defaults.ts:44`) and falls back to `/rtc`. `http(s)` is mapped to `ws(s)`.
  - The Rust SDK does the same and keeps any path prefix (`livekit-signaling/src/lib.rs` `get_livekit_url`: `path_segments_mut().push("rtc")`).
  - **Strip a trailing `/` from `endpoint`** before passing it to Rust. Otherwise the result is `.../livekit//rtc`, because JS normalises the slash and Rust does not.
- **Room options used by Fluxer:**
  ```
  adaptiveStream: false, dynacast: true, autoSubscribe: false (connect option)
  publishDefaults.screenShareEncoding = {maxBitrate: ceiling(9 Mbps default), maxFramerate: 30, priority: 'high'}
  publishDefaults.videoCodec/backupCodec from camera policy (irrelevant for us)
  e2ee: {keyProvider: ExternalE2EEKeyProvider, worker}   // only when e2ee_key is non-null
  ```
- **Order of operations with E2EE:** `keyProvider.setKey(e2ee_key)`, then `room.setE2EEEnabled(true)`, then `room.connect(...)`. If key setup fails, the client refuses to join.
- **Fork vs upstream:**
  - I diffed `fluxer_app/pkgs/livekit-client/src` (NOTICE: vendored from client-sdk-js **v2.22.3, commit 53dd840**) against npm `livekit-client@2.22.3/src`, after stripping comments and re-printing both with TS and Prettier.
  - The changes are client-side only:
    - codec preference / H.264 profile ranking (`RTCEngine.setPublisherCodecPreferences`)
    - `subscriberVideoCodecExclusions`, `h264HardwareProfiles` options
    - a separate `audioPublishOptions` for screen-share audio in `setScreenShareEnabled`
    - E2EE sender re-keying on codec change
    - a **custom AV1 E2EE format** (below)
    - timers and lint refactors
  - `api/SignalClient.ts`, the protobuf version (`@livekit/protocol 1.53.1`), the join flow and the URL building are unchanged.
  - **Nothing breaks an unmodified Rust SDK at the signalling level.**
- **Rust settings:**
  ```rust
  let mut opts = RoomOptions::default();
  opts.auto_subscribe = false;      // match Fluxer; subscribe explicitly to watched streams
  opts.adaptive_stream = false;
  opts.dynacast = true;             // encoder pauses when nobody watches
  opts.single_peer_connection = true; // default, same as JS
  #[allow(deprecated)] { opts.e2ee = e2ee_options; }  // NOT opts.encryption, see §2
  let (room, events) = Room::connect(endpoint.trim_end_matches('/'), &token, opts).await?;
  ```

## 2. E2EE

Code:
- `fluxer_app/src/features/voice/engine/VoiceE2EEKeyProvider.ts`
- `pkgs/livekit-client/src/e2ee/{KeyProvider.ts,utils.ts,constants.ts}` (unchanged vs upstream)
- `pkgs/livekit-client/src/e2ee/worker/FrameCryptor.ts` (modified)
- status toggling: `fluxer_app/src/features/voice/state/ChannelE2EEStatus.ts` and `engine/MediaEngineFacade.ts` `initializeE2EEStatusSync` (~L886)

Docs say: *"The server creates that key, and this isn't end-to-end encryption"*. It is a room-wide shared key.

**Key handling (exact):**
- `ExternalE2EEKeyProvider()` forces `sharedKey: true, ratchetWindowSize: 0, failureTolerance: -1`. The other options are defaults: `ratchetSalt "LKFrameEncryptionKey"`, `keyringSize 16`, `keySize 128`.
- `setKey(e2ee_key)` is called with the **string**. It is **not base64-decoded**. The UTF-8 bytes of the 43-char string are imported as **PBKDF2** key material (`createKeyMaterialFromString`).
- Derivation: PBKDF2-SHA256, salt = UTF-8 `"LKFrameEncryptionKey"`, **100 000 iterations**, giving an **AES-GCM-128** key. Key index is 0. There is no ratcheting and no rotation.
- Frame format is standard LiveKit:
  - AES-GCM with a 12-byte IV built from SSRC, timestamp and a counter.
  - Trailer `[iv(12)] [ivLength=12] [keyIndex]`.
  - Clear header bytes: VP8 key frame 10, VP8 delta 3, Opus 1. H.264 is NALU-aware (headers kept clear, RBSP escaping). VP9 is whole-frame (0 clear bytes).
  - The SIF trailer comes from the server join response, handled by the SDK.
- **Fluxer-specific:** AV1 frames use a custom scheme (`e2ee/worker/av1Utils.ts`). Only the OBU payload ranges are encrypted, and the IV and tag go into an appended **metadata OBU (type 5, magic `0x4c 0x4b`, version 1)**. Upstream JS refuses AV1 E2EE, and the Rust SDK does not implement this format. **AV1 plus E2EE is incompatible.**
- **Data channel is NOT encrypted:** Fluxer passes `e2ee:` (legacy), not `encryption:`, so `isDataChannelEncryptionEnabled = false` (`pkgs/livekit-client/src/room/Room.ts` `setupE2EE`). In Rust, `opts.encryption = Some(..)` turns on DC encryption (`livekit/src/room/mod.rs:639`), and official clients could not read our data packets. **Use the deprecated `opts.e2ee` field.**

**Rust SDK compatibility:** yes for Opus, VP8 and H.264. It uses the same LiveKit native FrameCryptor and PBKDF2 derivation, and LiveKit's cross-SDK interop target.
```rust
let kp_opts = KeyProviderOptions {
    ratchet_window_size: 0,                 // JS: 0 (Rust default 16)
    ratchet_salt: b"LKFrameEncryptionKey".to_vec(),
    failure_tolerance: -1,
    key_ring_size: 16,
    key_derivation_algorithm: KeyDerivationAlgorithm::PBKDF2, // default
};
let kp = KeyProvider::with_shared_key(kp_opts, e2ee_key.as_bytes().to_vec()); // raw string bytes!
let e2ee = E2eeOptions { encryption_type: EncryptionType::Gcm, key_provider: kp };
```
Verify VP9 in a test call. I could not inspect the prebuilt libwebrtc FrameCryptor's VP9 clear-byte rule, so avoid VP9 with E2EE.

**When e2ee_key is null or present:**
- The gateway sends a key only if the joining connection is `e2ee_capable` **and** E2EE is enabled. That means the platform-wide rollout, or the guild feature `VOICE_E2EE` (`fluxer_gateway/src/fluxer_gateway/voice/region.gleam` `room_key`, `e2ee.gleam`).
- `e2ee_capable` comes from the IDENTIFY `properties.e2ee_capable` (`fluxer_app/src/features/platform/utils/ClientInfo.ts:343`). **Gateway agent: send `e2ee_capable: true`.**
  - If we send false and everyone in the channel is capable, the join is refused with `VOICE_E2EE_REQUIRED` (bots excepted).
- P2P grants never carry a key.

**Runtime toggle (must implement):** official clients compute a channel status from all voice states in the channel (`computeChannelE2EEStatus`). The guild must have `VOICE_E2EE`; DMs skip that check.
- all `e2ee_capable` gives `'encrypted'`, so `setE2EEEnabled(true)`
- a mix gives `'broken'`, so `setE2EEEnabled(false)`. Everyone then sends **plaintext**, and decrypt passes frames through.
- none capable gives `'none'`, and nothing changes.

In Rust, re-evaluate on every VOICE_STATE_UPDATE for our channel and call `room.e2ee_manager().set_enabled(bool)`. A disabled native cryptor passes frames through both ways.

## 3. Publishing a screen share

Code:
- `fluxer_app/src/features/voice/engine/v2/VoiceEngineV2AppScreenShareLiveKitFlows.ts` (~L338, L404, L455)
- `utils/ScreenShareOptions.ts`, `utils/AudioPublishOptions.ts`
- `utils/CodecCapabilityDetector.ts`, `utils/ScreenShareCodecSelection.ts`
- `engine/VoiceTrackSource.ts`
- `packages/voice_engine_v2/src/policies/voiceStats.ts:9`

### 3.1 Tracks
| | Video | Audio |
|---|---|---|
| LiveKit source | `screen_share` (proto `SCREEN_SHARE`). Rust: `TrackSource::Screenshare` | `screen_share_audio`. Rust: `TrackSource::ScreenshareAudio` |
| `stream` field | `"screen_share"` | `"screen_share"` (`SCREEN_SHARE_AUDIO_PUBLISH_OPTIONS.stream`) |
| track name | not set by Fluxer (SDK default). **Do not** include `.candidate.` (marks migration candidates, §4.2) | not set. Viewers also accept the labels `screenaudio`, `screenshareaudio`, `systemaudio` |
| options | see 3.2 | Opus, `maxBitrate 128000`, `priority high`, `dtx: false`, `red: true`, **stereo** (`forceStereo`), 48 kHz, 2 channels, no echo cancellation, noise suppression or auto gain |

Exactly one screen-share video publication per participant is expected. Viewers pick the best non-candidate one (`ScreenSharePublicationMigration.ts` `selectBestScreenSharePublication`).

### 3.2 Video encoding defaults

**Presets** (`STREAMING_MODE_PRESETS`):

| Mode | Resolution | Frame rate | Content hint |
|---|---|---|---|
| `screenshare` (default) | `high` (1920x1080) | 30 | `text` |
| `gaming` | `ultra` (2560x1440) | 60 | `motion` (dropped except for device capture) |

**Tier caps** (`packages/constants/src/LimitConstants.ts:79-85`, `utils/VideoQualityCaps.ts`):
- Free: **720p, 30 fps**.
- Premium (`feature_higher_video_quality`) or P2P: 2160p, 120 fps.
- Bitrate ceiling: `max_screen_share_bitrate` = **9 Mbps** default (range 1-50 Mbps).
- These come from the instance limits (`LimitResolver`) and are clamped client-side. I found no server-side enforcement; respect them anyway.

**Resolutions** (`DIMENSIONS`): 240p 426x240, 480p 854x480, `medium` 1280x720, `high` 1920x1080, `ultra` 2560x1440, `source` 3840x2160. When the source is larger, it is scaled to the rung's pixel budget, keeping aspect ratio and even dimensions.

**Bitrate** = max(rung floor, 0.02 bits/px/frame × pixels × fps), clamped to the ceiling. Floors in kbps (`BITRATE_KBPS`):

| Rung | 15 fps | 30 fps | 60 fps |
|---|---|---|---|
| 480p | 1200 | 2000 | 3000 |
| 720p | 2000 | **3000** | 4500 |
| 1080p | 3000 | **4500** | 6000 |
| 1440p | 4000 | 5500 | 6000 |
| 2160p | 4500 | 6000 | 6000 |

**Degradation preference** (`resolveScreenShareDegradationPreference`):
- `maintain-resolution` for the `source` rung, `text`/`detail` hints, or bitrate under 500 kbps.
- otherwise `maintain-framerate`.
- device capture uses `balanced`.

**Encoding priority:** `priority: 'high'`, `networkPriority: 'high'`.

**Simulcast: off** for screen share (`resolveScreenShareLayering`). VP9 and AV1 use SVC `L1T3`, or `L1T1` on hardware. Only one layer is sent.

**Codec choice:**
- Preference is `av1 > h265 > h264 > vp9 > vp8` (`CODEC_PREFERENCE`), filtered by what the sender can encode. AV1 and H.265 are opt-in only.
- The choice is then intersected with the viewers' advertised decode sets (§4.1).
- The fallback is `vp8` (`LAST_RESORT_VIDEO_CODEC`).
- The server-side comment says LiveKit "doesn't accept H.264 from Firefox on Linux" (`CodecCapabilityDetector.ts:191`). Firefox's H.264 is packetization-mode/profile-specific, so test our H.264 output.

**Recommended v1 settings (Rust):**
```rust
TrackPublishOptions {
    source: TrackSource::Screenshare,
    stream: "screen_share".into(),
    video_codec: VideoCodec::VP8,        // safest: everyone decodes it, E2EE identical. H264 (VAAPI/NVENC via video_encoder) as option
    simulcast: false,
    video_encoding: Some(VideoEncoding { max_bitrate: 3_000_000 /*720p30*/ or 4_500_000 /*1080p30*/, max_framerate: 30.0 }),
    degradation_preference: Some(DegradationPreference::MaintainResolution), // text-heavy default ("screenshare" mode)
    dtx: false, red: true, ..Default::default()
}
// audio
TrackPublishOptions {
    source: TrackSource::ScreenshareAudio, stream: "screen_share".into(),
    audio_encoding: Some(AudioEncoding { max_bitrate: 128_000 }), dtx: false, red: true, ..Default::default()
}
// NativeAudioSource::new(AudioSourceOptions{echo_cancellation:false, noise_suppression:false, auto_gain_control:false}, 48000, 2, queue_ms)
```
Stereo risk: JS sets `stereo` on the AddTrackRequest and munges `stereo=1`. The Rust SDK only munges `stereo=1` in the single-PC offer (`livekit/src/rtc_engine/peer_transport.rs:338`). Verify that viewers receive two channels; if not, patch the SDP munging or the AddTrackRequest.

### 3.3 Gateway state required for viewers to see the stream
- **`self_stream: true` is mandatory.** The official UI drops screen-share tiles whose publisher voice state doesn't have `self_stream === true` in the same channel (`components/useVoiceCallTracksAndLayout.ts:233-241`).
  - When `self_stream` goes false, viewers stop watching (`MediaEngineFacade.ts:1842`).
- Order:
  1. Publish the tracks.
  2. Send op 4 VOICE_STATE_UPDATE with the full state (`guild_id`, `channel_id`, `connection_id`, `self_mute`, `self_deaf`, `self_video:false`, `self_stream:true`, `viewer_stream_keys`).
- On stop: unpublish, then send `self_stream:false`. See `engine/VoiceChannelConnector.tsx` `syncVoiceStateToServer`.
- A connection without the STREAM permission always gets `self_stream=false` from the server.
- **No mic track needed.** A stream rides on the existing voice connection, and nothing requires a microphone publication. We must be joined to the voice channel, because the stream is published on our own LiveKit connection.
- **Stream key** = `{guild_id}:{channel_id}:{connection_id}` or `dm:{channel_id}:{connection_id}` (`components/StreamKeys.ts`, `fluxer_docs/src/content/docs/http-api/streams.mdx`).

## 4. Data-channel protocols and HTTP side channels

There are no participant attributes, metadata or RPC. There are exactly two reliable `publishData` topics. Both use JSON, are optional for interop, and are recommended.

### 4.1 `fluxer.rtc.codec-negotiation.v1`
Source: `engine/ScreenShareCodecNegotiation.ts`, `utils/ScreenShareCodecSelection.ts`.

**Messages** (max 16 KB, at most 16 codec entries):
- `op 1` SELECT_PROTOCOL: `{"op":1,"d":{"protocol":"livekit","data":{"mode":"livekit-sfu"},"codecs":[...],"rtc_connection_id":"rtc_<uuid>","experiments":[]}}`.
  - Sent on connect, on participant-connected and on reconnect.
  - When it is received from an identity we haven't answered, reply once with our own op 1.
- `op 14` SESSION_UPDATE: `{"op":14,"d":{"video_codec":"H264","media_session_id":"media_<uuid>","reason":"connected|data|participant-connected|participant-disconnected|reconnected|manual","codecs":[...]}}`.
  - The publisher sends it when its chosen codec changes.
- Codec entry: `{"name":"opus"|"AV1"|"H265"|"H264"|"VP9"|"VP8","type":"audio"|"video","payload_type":n,"rtx_payload_type":n,"priority":n,"encode":bool,"decode":bool}`.
  - Fixed table: opus 120/prio 1000; AV1 101/102/5000; H265 105/106/4000; H264 103/104/3000; VP9 109/110/2000; VP8 107/108/1000.

**Publisher selection:**
- The first codec in its preference that it can encode **and** every *viewer* can decode.
- Viewers = remote participants whose voice state `viewer_stream_keys` contains the stream key (or is unknown).
- Participants that haven't advertised within **3 s** restrict the choice to `h264/vp9/vp8`.
- Codec changes are suppressed for 10 s after a change.

**Our client:**
- As viewer: send op 1 with `decode: true` only for codecs we can decode **and** decrypt. Recommend `VP8, H264` (plus `VP9` once verified). Send `AV1:false, H265:false`. This forces official publishers off AV1, H.265 and VP9 for us.
- As publisher: advertise `encode:true` only for VP8/H264. We may ignore remote sets and simply publish VP8.

### 4.2 `fluxer.rtc.screen-share-migration.v1`
Source: `engine/ScreenSharePublicationMigration.ts`.

- Used when a publisher republishes with a new codec. It publishes a second track whose name contains `.candidate.`, then exchanges `op 1 CANDIDATE`, `2 READY`, `3 COMMIT`, `4 ABORT` and `5 BREAK` (fields: `migration_id`, `generation`, `previous_track_sid`, `candidate_track_sid`, `codec`, `reason`).
- Viewer timeouts: 6.5 s for the ready probe, 10 s for the state.
- v1 can ignore it entirely:
  - As publisher: never migrate (unpublish and republish).
  - As viewer: pick the screen-share publication without `.candidate.` in its name, and re-subscribe when publications change.

### 4.3 HTTP (user tokens only; bots get 403)
Docs: `fluxer_docs/src/content/docs/http-api/streams.mdx`; constants in `packages/constants/src/StreamConstants.ts`.

**Previews:** the publisher uploads a JPEG.
- Either `POST /v1/streams/{key}/preview/upload-url` with `{channel_id}` and then `PUT` to the returned URL, or `POST /v1/streams/{key}/preview` with `{channel_id, thumbnail: base64}`.
- Size: max 640 px on the long edge, at most 1 MB, JPEG quality 0.7 dropping to 0.4.
- Timing: the first upload is retried every 1 s (up to 10 tries), then every 4 min ±1 min.
- Viewers `GET /v1/streams/{key}/preview` every 60 s for hover cards. This is optional but nice.

**Region:** `PATCH /v1/streams/{key}/stream {region}` is optional.

**Viewer list:** derived from other voice states' `viewer_stream_keys` (spectator UI, join sounds). The gateway keeps at most **256 keys** per connection (`fluxer_gateway/src/fluxer_gateway/voice/stream_key.gleam`). I found no viewer-count limit.

## 5. Watching others' streams

**Discovery:**
- Source 1: the voice states in our channel with `self_stream: true`. That gives `connection_id`, so the stream key and the participant identity `user_{user_id}_{connection_id}`.
- Source 2: LiveKit remote publications with source `screen_share` / `screen_share_audio` for that identity.
- With `auto_subscribe=false` we still receive every publication (unsubscribed).

**Watch:**
1. Send op 4 VOICE_STATE_UPDATE with `viewer_stream_keys: [key, ...]`.
   - The gateway validates each key: same guild/scope and channel as **our own voice state**, and the owner connection present in that channel. Otherwise the error is `VOICE_INVALID_STATE` or `VOICE_CONNECTION_NOT_FOUND` (`fluxer_gateway/src/fluxer_gateway/voice/connection.gleam` `resolve_keys`, `stream_key.gleam` `validate_one`).
   - So **watching requires being joined to that voice channel**, as a viewer only: no mic, `self_mute` allowed.
2. Send codec-negotiation op 1 (§4.1), so the publisher picks a codec we can decode.
3. Call `publication.set_subscribed(true)` on the screen-share video **and** the screen-share-audio publication. Request the high layer: `set_video_quality(VideoQuality::High)`.
   - The official client also sends `setVideoDimensions` from the tile size (`utils/ScreenShareSubscriptionPolicy.ts`). Screen share is single-layer, so this matters little.
4. Decryption is automatic once `opts.e2ee` is set: the Rust E2eeManager attaches a receiver FrameCryptor on subscribe if the publication's encryption type is not `None`. The §2 enable/disable toggle applies here too.

**Stop:** unsubscribe, then remove the key from `viewer_stream_keys`. When a publisher's `self_stream` goes false, stop watching.

`connection_id` ordering etc. is not needed. LiveKit token permissions allow subscribing to everything. Gating is UI and gateway state, not SFU permissions.

## 6. P2P mesh (`p2p: true` grants)

Docs: `gateway/events.md` "Peer-to-peer voice" (~L898), `gateway/commands.md` "Voice Signal" (op 13).
Code: `fluxer_app/src/features/voice/engine/mesh/*` (about 1500 lines).

**What it is:**
- For 2-4 participants (`max_participants`), every pair has a direct RTCPeerConnection. Only STUN is used: no TURN and no E2EE beyond DTLS.
- Signalling is relayed through the gateway: op 13 `{guild_id, channel_id, to: connection_id, data}`, received as dispatch `VOICE_SIGNAL {from, user_id, data}`.
- `data` format (`VoiceMeshSignal.ts`):
  - `{t:'offer'|'answer', g, sdp}`
  - `{t:'ice', g, c}`
  - `{t:'need-offer', g, restart?}`
  - `{t:'tracks', v, tracks:[{src,sid:"TR_<conn>_<src>",m,w?,h?}]}`
  - `{t:'want', v, sids}`
- The offerer is the side with `localConnectionId < remoteConnectionId`. It adds 4 fixed `sendrecv` transceivers in the order `microphone, camera, screen_share, screen_share_audio`.

**When it is used:**
- An empty channel, when the joiner sent `p2p: true` and the server agrees.
- Channels with `rtc_p2p` set, which never switch to LiveKit.
- Joining an active P2P channel **without** `p2p:true` is refused with `VOICE_P2P_CONSENT_REQUIRED`.
- A P2P call switches to LiveKit when any participant sends `p2p:false` on its own connection. Everyone then gets a LiveKit VOICE_SERVER_UPDATE.

**Effort:** moderate, about 1-2k lines with the `libwebrtc` crate directly (PC per peer, glare and generation handling, ICE restart, track-interest messages). It is independent of LiveKit.

**Recommendation: skip in v1.**
- Never send `p2p:true` on a fresh join, so we always get LiveKit.
- On `VOICE_P2P_CONSENT_REQUIRED`: join with `p2p:true`, ignore the mesh grant, and immediately send a voice-state update with `p2p:false`. This forces the channel onto LiveKit, then wait for the LiveKit grant. Doing this disrupts others' calls briefly.
- It does not work for `rtc_p2p` channels; report them as unsupported.

## 7. Desktop native helpers (`fluxer_desktop/native/*`) and how the desktop app captures

None of the Linux helpers touch video frames. Chromium does all video capture and encoding.

- **`hardware-encoder`** (`src/lib.rs`, napi): a **capability probe only**.
  - `get_hardware_encoder_capability()` dlopens `libcuda`/`libnvidia-encode` to test NVENC h264/h265, or VideoToolbox on macOS.
  - It has no VAAPI and no encode path.
  - The result only feeds codec policy, and on Linux NVENC is ignored for publishing (`CodecCapabilityDetector.ts:201-207`).
  - Not useful to us; use the Rust SDK's `VideoEncoderBackend::{Vaapi,Nvenc}` instead.
- **`linux-portals`** (zbus and x11rb, napi): GlobalShortcuts, settings, screen lock and similar, plus **window-to-PID resolvers**:
  - X11 `_NET_WM_PID` (`x11.rs:54`)
  - KWin `org.kde.KWin.Window` (`kwin.rs:59`)
  - GNOME Shell Eval (`gnome_shell.rs:64-92`)
  - It has **no ScreenCast/PipeWire code**. The desktop app gets screen capture from Chromium's built-in portal client via `desktopCapturer.getSources` (`fluxer_desktop/src/main/DisplayMedia.ts:141-235`).
  - There is no restore-token persistence. Cursor is `never` for window shares and `always` for screens (`voice_screen_share_manager/DisplayMediaCapture.ts:22-25`).
  - The resolvers are plain functions, easy to lift out of the napi wrapper (AGPL, fine).
- **`linux-audio-capture`** (crate `pipewire 0.10.1`; the core is pure Rust behind a thin napi `lib.rs`): **per-app audio**. This is the most reusable crate.
  - It creates a hidden 48 kHz stereo `support.null-audio-sink` (`fluxer-screen-share`, `Audio/Sink/Internal`) and links matching `Stream/Output/Audio` nodes' ports into it with `link-factory`. It reads the sink monitor with a capture stream (`stream.capture.sink=true`).
  - Code: `pipewire/common.rs`, `routing.rs`, `stream_ops.rs`.
  - Output: **F32LE, 48 kHz, 2 channels**, chunks of at most 20 ms (`audio_contract.rs`).
  - Rules match exact node properties (`application.process.id`, `pipewire.sec.pid`, `application.name`, `application.process.binary`, `node.name`, `target.object`).
  - Self-exclusion covers its own PID tree, the exe name and `Fluxer*`/`Electron`.
  - A shared **window** is resolved to a PID (`fluxer_desktop/src/main/LinuxAudioCapture.ts:217-232`: X11, then KWin, then GNOME). Patterns are then built for that PID **and its whole process tree**, re-scanned every 2 s (`index.js` ~L121-169).
  - Wayland portal window shares cannot be mapped to a PID, so they fall back to the desktop mix minus Fluxer (`ScreenShareStartFlow.ts:531-536`).
  - Frames go over IPC to the renderer, into a `MediaStreamTrackGenerator(AudioData f32)`, and are published as `screen_share_audio` with the options in §3.1.
- **Desktop audio policy** (`utils/ScreenShareStartFlow.ts:448-560`): a window share gets per-window PID audio. A screen share gets system or selected-app audio, or none, depending on settings. Chromium loopback audio is never used.

**For our app** (screen = no audio, window = that app's audio only):
- **Video:**
  - Run our own xdg-desktop-portal ScreenCast (ashpd), with `SourceType::Monitor` or `Window`, a cursor mode, and a persisted restore token.
  - Read PipeWire video (SHM or dmabuf) and push it into `NativeVideoSource`.
  - Alternative: the Rust SDK's `libwebrtc::desktop_capturer::DesktopCapturer` (Screen/Window, using libwebrtc's PipeWire portal capturer on Wayland). Its window-to-PID story is the same problem.
- **Window audio:**
  - Get the PID with the `linux-portals` resolvers (X11, KWin, GNOME).
  - On Wayland portal window picks, the PID is unknown. Ask the user to choose the app from the PipeWire `Stream/Output/Audio` list (`application.name` / `application.process.id`), which is what Fluxer's "specific apps" mode does (`utils/LinuxAudioSourceRules.ts`).
  - Capture with the `linux-audio-capture` routing core and feed 10 ms stereo F32-to-i16 frames to `NativeAudioSource`.
  - Publish `screen_share_audio` only for window shares.

## 8. Biggest compatibility risks (ordered)
1. **`self_stream`/`viewer_stream_keys` not sent.** The stream is then invisible in official clients, and watching is refused or ignored.
2. **E2EE key misuse.** The key must be raw string bytes into PBKDF2 (not base64-decoded), with a shared key, ratchet window 0. Use the legacy `e2ee` field: `encryption` turns on DC encryption and breaks the JSON protocols. The runtime `set_enabled` toggle must follow voice-state capability.
3. **Codecs.** AV1 E2EE is a Fluxer-custom format the Rust SDK cannot handle. H.265 and AV1 decode may be missing, and VP9 E2EE is unverified. Publish VP8 (or H.264), and advertise decode only for VP8/H.264 via `fluxer.rtc.codec-negotiation.v1`.
4. **`e2ee_capable: true` must be in IDENTIFY**, or E2EE channels refuse the join.
5. **P2P channels** (`rtc_p2p`, or small calls started P2P) are unreachable without mesh support. Use the `p2p:true` then `p2p:false` workaround except for `rtc_p2p`.
6. **Screen-share audio stereo** may arrive as mono through the Rust SDK; verify it. Also strip any trailing `/` from the endpoint.
7. **Wayland window audio:** the portal gives no window identity, so app selection must be manual.

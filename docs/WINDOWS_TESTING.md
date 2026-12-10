# Windows: checks that need other hardware

The Windows port was developed and tested on one machine (Windows 11, NVIDIA RTX 4080 SUPER plus the AMD integrated GPU of a Ryzen 7 9800X3D, one monitor, one camera). Everything below is untested or only reasoned about. Each item says what to do and what a failure looks like, so anyone with the right hardware can run it and report back.

Tests marked `#[ignore]` need real hardware: `cargo test -- --ignored`, or by name, for example `cargo test camera_source -- --ignored --nocapture`.

## GPU and encoder matrix

The video path is: capture, compositor, H.264 Media Foundation transform (MFT), RTMP and MP4.

| Hardware | What to check | Failure looks like |
|---|---|---|
| NVIDIA (NVENC) | Done on RTX 4080 SUPER: stream, record, 1080p60 | n/a |
| AMD (AMF) | `streams_the_screen_and_the_microphone_to_a_local_rtmp_server` and `recording_writes_a_playable_mp4...` with an AMD GPU as the only GPU | Encoder fails to open, no frames, green or corrupt picture, or an `ffmpeg` decode error |
| Intel (QuickSync) | Same two tests on an Intel iGPU | Same as above |
| No hardware encoder (VM, old PC) | Set the encoder to software in Settings and run the same tests | Frame rate below the target, `frames_failed` growing |
| Two GPUs (laptop with iGPU and dGPU) | Capture on a monitor driven by the iGPU while the dGPU encodes | Black frames, device-removed errors, or very high CPU from cross-adapter copies |

Also watch for:

- A hardware MFT that emits `MF_E_TRANSFORM_STREAM_CHANGE`. The code now renegotiates, but no test could trigger it. Look for `renegociar la salida` in the log.
- Hardware MFTs that need `MFT_MESSAGE_SET_D3D_MANAGER` before they accept input. If the encoder opens but yields no frames, this is the first suspect.
- AAC delay: `aac.rs` assumes a fixed 2112-sample delay. Measure real audio/video offset with a clap test (about 20 ms of drift is possible).

## GPU compositing

Captured frames stay in a D3D11 texture (`platform::gpu`), layers are drawn by a pixel shader (`platform::render`), and BGRA to NV12 conversion also runs on the GPU. A hardware encoder reads that NV12 texture directly (`IMFDXGIDeviceManager`), so the video frame does not come back to memory. The software encoder, and a hardware encoder that refuses the shared device, still get a memory copy and log `El codificador de vídeo recibe los fotogramas por memoria`. The CPU compositor (`compose::render_cpu`) is still the fallback and the reference in tests. Text, chat, alerts, video files, camera and web frames are made on the CPU and uploaded once per frame.

Checks that need other machines:

- The shared device is created on the default adapter (`D3D11CreateDevice` with no adapter). On a laptop with an iGPU and a dGPU, Windows may pick the iGPU while the game and the monitor use the dGPU: look for high CPU, a black capture, or `Captura de pantalla: no se pudo copiar el fotograma` in the log.
- No hardware D3D11 device (VM, remote desktop session, very old PC): the code falls back to the WARP software adapter, logged as `Sin GPU de hardware para D3D11`. Check the app still starts, composes and encodes with software.
- Device removal (driver update or crash, TDR, GPU unplugged on a laptop dock): the shared device is never recreated, so the picture would freeze until the app restarts. Test by disabling the GPU in Device Manager while streaming. Needs a device-lost handler.
- Intel and AMD iGPUs: the parity tests `the_gpu_compositor_matches_the_cpu_one` and `nv12_from_the_gpu_matches_the_cpu_conversion` pass on NVIDIA. Run them on AMD and Intel (small differences in filtering or `erf` precision could exceed the tolerances).
- 4K and larger canvases: `render` rejects anything above 16384 px; check 3840x2160 at 60 fps.
- Memory: every captured frame is a new 14 MB texture at 1440p. Watch GPU memory in Task Manager during a long stream.
- Zero-copy to the encoder was tested only on NVIDIA (NVENC). On AMD, Intel and laptops with two GPUs, check that the log does not say the encoder gets frames from memory, and that colors are right in the recording.
- Without a hardware D3D11 device (WARP), the GPU compositor and the NV12 shader are not used: the CPU compositor runs instead. Capture frames are still GPU textures, so every CPU read does a readback. Test on a VM or a remote desktop session.
- `GpuImage::read_back` creates a new staging texture on each call and holds the context lock while the GPU drains. With the preview on, expect small stalls in capture callbacks. A pooled staging texture would help.
- Render targets, capture textures and staging textures are created and released every frame. A small pool would cut driver churn at 4K60.
- A layer whose texture cannot be created (for example an image larger than 16384 px) is skipped in the GPU path, with no log line.
- Small shadows are sharper on the GPU than on the CPU, and the GPU rounds NV12 values to nearest while the CPU truncates. The parity tests tolerate both.
- Shaders are compiled as shader model 5, so feature level 10 hardware cannot use the GPU path.
- `frame_health` (called by the UI) reads a whole captured frame back to sample a few pixels. It is cheap at the UI refresh rate but wasteful: a sampled read would be better.

Benchmark: `cargo test --release cpu_cost -- --ignored --nocapture` records 1080p60 for 15 s and prints the process CPU. Results on a Ryzen 7 9800X3D (16 threads), RTX 4080 SUPER, 2560x1440 capture, hardware encoder:

| Stage | Screen only | With text and countdown |
|---|---|---|
| CPU compositor (before) | 191 % of a core | 206 % |
| GPU capture and compositor | 43 % | 36 % |
| Plus GPU NV12 conversion | 9 % | 10 % |
| Plus NV12 texture straight into the encoder | 2 % | 2 % |

Run it on a 4-core laptop and on a 4K monitor, and compare with OBS on the same scene. The benchmark has no UI, so the preview is not rendered; with the app open the preview adds one render and a small readback.

## Capture

- Several monitors with different DPI scales (100 %, 150 %, 200 %): captured size equals the monitor's pixel size, sources not blurry or offset. The web source forces a rasterization scale of 1.0 for this reason.
- Connect and disconnect a monitor while a display source exists: a source for a monitor that is gone must show "not connected", never another monitor. Display ids come from the device name (`\\.\DISPLAY2`), not the enumeration order.
- Window capture: minimise, close, resize and move a captured window to another monitor. Known gap: a closed window or unplugged camera leaves the last frame frozen and `frame_health` still says `Ok`.
- Camera: unplug and replug while live, a camera used by another app, cameras that only offer MJPEG or only YUY2, and a virtual camera (OBS Virtual Camera).
- Fullscreen exclusive games: Windows.Graphics.Capture may show black. Test borderless and exclusive modes.
- HDR monitors: captured colours look washed out or too dark.

## Audio

- Microphone and speaker loopback with several devices; unplug the default device while streaming.
- Bluetooth headsets that switch to 16 kHz when the microphone opens.
- Devices at 44.1 kHz, 48 kHz and 96 kHz.
- Instagram destinations (44.1 kHz) added before and after the stream starts. The late case is covered by `a_destination_added_over_a_recording_gets_its_bitrate_cap_and_audio_rate`, but not against a real server.

## Streaming

- Real servers: Twitch, YouTube, Kick, Instagram. Only local `ffmpeg -listen` servers were used.
- Twitch with a Twitch alerts source: confirm the stream carries the alert and a second, non-Twitch destination does not (`twitch_destinations_get_the_alerts_and_the_others_do_not` does this locally). This runs two encoders: watch GPU and encoder-session limits on consumer NVIDIA cards.
- Add an alerts source while live: it only reaches Twitch after restarting the stream (known limitation).
- Stop and start the stream and the recording in every order (record, stream, stop stream, stop record, and the reverse). There is no automated test for the order combinations.
- Disconnect the network during a stream and reconnect: the destination should recover without restarting the encoder.
- Long run: a 2-hour stream and recording. Watch memory, thread count (`midulive-*` threads) and the MP4 index.
- Kill the process during recording: the MP4 may be left without its final index. The recorder checkpoints periodically, but recovery was never tested.
- Disk nearly full while recording (under 2 GB free stops it): the UI must show the error. Fixed in code, never seen with a full disk.

## Web sources (WebView2)

- A machine without the WebView2 runtime (clean Windows 10): the source stays empty and the log warns; the app must not crash or reopen the page in a loop.
- Heavy overlays (animated alerts at 60 fps) at 1080p: snapshots are PNG, so expect a lower real frame rate than requested.
- Page audio is not mixed into the stream (known gap).
- Transparent background really transparent over a video source.

## Packaging and CI

- Run `scripts/package.ps1` on a machine without Rust or the Visual C++ runtime and start the zip. The exe links the C runtime statically (`.cargo/config.toml`).
- SmartScreen prompt on first launch (the exe is not code-signed).
- GitHub Actions have never run: `ci.yml` (macOS and Windows) and the `windows` job of `release.yml`. First run may show:
  - Media Foundation missing on `windows-latest` (Windows Server). Tests that need the H.264 and AAC transforms would fail: `recording_writes_a_playable_mp4...`, `video::tests::the_software_encoder...`, `aac_encodes_blocks_at_requested_bitrate`.
  - UI tests of the macOS job needing a window server.
  - `MIDULIVE_TWITCH_CLIENT_ID` secret missing for the Windows job.
- `THIRD_PARTY_LICENSES.md` must be regenerated (`scripts/licenses.sh`, needs `cargo-about`) before publishing: `windows`, `windows-core` and `webview2-com` are missing.
- `release.yml` has no manual retry: if the Windows job fails, the release already exists without the zip.

## Known gaps worth re-checking after changes

Not bugs to hunt, but behaviour that differs from macOS: scene transitions, background removal, HEVC and Enhanced Broadcasting, vertical canvas, web page audio, dynamic bitrate, window and camera reconnect, `--import-obs` and `--selftest` command lines.

## Deferred minor findings from the final review

Recovery keyframes are forced as IDR frames. The video file source ends at the first stream that ends. COM is initialised as a side effect in `video.rs` and `aac.rs`. A `Lane` has no `Drop`. Removing the last Twitch destination blocks the UI for up to 500 ms. Frame identity is an `Arc` address. The D2D text context is not recreated after a device loss.

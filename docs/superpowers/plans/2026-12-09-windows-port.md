# Port de Midulive a Windows: plan de implementación

> **Para agentes:** SUB-SKILL REQUERIDA: usar superpowers:subagent-driven-development (recomendado) o superpowers:executing-plans para implementar este plan tarea a tarea. Los pasos usan casillas `- [ ]`.

**Goal:** Que `cargo run --release` en Windows 10/11 x64 abra Midulive y emita por RTMP a varios destinos, sin cambiar el comportamiento en macOS.

**Architecture:** `crates/platform` pasa a tener dos backends (`macos/`, `windows/`) con las mismas rutas públicas. El motor (`src/engine`) deja de nombrar tipos de objc2 (`CMSampleBuffer`, `CVPixelBuffer`, Metal) y usa tipos neutros definidos en `platform`. En Windows: Windows.Graphics.Capture, Media Foundation, WASAPI, D3D11 y WebView2 mediante el crate `windows`.

**Tech Stack:** Rust 2024, GPUI (`vendor/gpui-pre`), crate `windows`, objc2 (solo macOS).

**Spec:** `docs/superpowers/specs/2026-12-09-windows-port-design.md`

## Global Constraints

- La app mantiene `#![forbid(unsafe_code)]`; todo `unsafe` nuevo vive en `crates/platform`.
- La ruta de macOS no cambia de comportamiento: el código de macOS solo se mueve o se envuelve.
- Sin ffmpeg, Electron ni Chromium. Dependencias nuevas solo si no hay alternativa en `windows`.
- Comentarios en español, commits convencionales (`feat(windows): …`, `refactor(platform): …`).
- Los commits NO llevan línea `Co-Authored-By` de Claude ni de Anthropic (regla del usuario, prevalece sobre cualquier otra atribución).
- Windows 10/11 x64. Fuera de alcance: Linux, instalador, auto-actualización, quitar fondo de cámara, Enhanced Broadcasting.
- Los controles sin equivalente en Windows se ocultan, no devuelven error.
- Rama de trabajo: `feat/windows-port`, un solo PR a `midudev/midulive`.

## Review Focus

1. Sin cámara o sin micrófono conectados: la lista queda vacía y la app no falla. Tareas 7 (cámara) y 8 (micrófono).
2. Ventana capturada que se cierra a mitad de emisión: la fuente se marca perdida y se recupera, sin cortar el stream. Tarea 7.
3. Sin codificador H.264 por hardware: se usa el software de Media Foundation o se muestra un error claro, nunca un pánico. Tarea 8.
4. Rutas con acentos o espacios (usuario `José Pérez`) en config, logs y grabaciones. Tarea 6.
5. Varios monitores con coordenadas negativas y escalado 125/150 %. Tarea 7.
6. Idioma del sistema distinto de es/en: cae a inglés. Tarea 4.

---

### Task 1: Rama de trabajo y línea base

**Files:** ninguno.

- [ ] **Step 1:** `git switch -c feat/windows-port`.
- [ ] **Step 2:** En Windows, `cargo check 2>&1 | tail -20`. Guardar la salida: es la línea base (se espera fallo por `objc2`, `rustix`, `dispatch2`).
- [ ] **Step 3:** `rg "rustix::|libc::" src crates build.rs` y anotar cada uso en la descripción del PR: son los puntos Unix a sustituir en las tareas 4 y 7.

### Task 2: Mover los módulos de macOS a `platform::macos`

**Files:**
- Move: `crates/platform/src/{aac,av,capture,cf,cg,ci,cm,consts,cv,input,iokit,metal,process,text,vision,vt,web}.rs` → `crates/platform/src/macos/`
- Create: `crates/platform/src/macos/mod.rs`
- Modify: `crates/platform/src/lib.rs`, `crates/platform/Cargo.toml`, `Cargo.toml`

**Interfaces:**
- Produces: las mismas rutas públicas de hoy (`platform::capture::list_devices`, `platform::vt::CompressionSession`, …), reexportadas con `#[cfg(target_os = "macos")] pub use macos::*;`.

- [ ] **Step 1:** `git mv` de los módulos listados; `macos/mod.rs` declara cada uno con `pub mod`.
- [ ] **Step 2:** `lib.rs`: `#[cfg(target_os = "macos")] mod macos; #[cfg(target_os = "macos")] pub use macos::*;`. `from_system_or` y `from_system` pasan a `macos/mod.rs`.
- [ ] **Step 3:** Mover las dependencias `objc2-*`, `block2`, `dispatch2` de `crates/platform/Cargo.toml` y de `Cargo.toml` a `[target.'cfg(target_os = "macos")'.dependencies]`.
- [ ] **Step 4:** Verificar en Windows: `cargo check -p midulive-platform` pasa (crate vacío). Verificar en macOS (autor): `cargo test` pasa igual que antes. Anotar en el PR que este paso es solo mecánico.
- [ ] **Step 5:** Commit `refactor(platform): mover los módulos de macOS a platform::macos`.

### Task 3: Función única para el `autoreleasepool`

**Files:**
- Modify: `crates/platform/src/lib.rs`; los ~60 usos de `objc2::rc::autoreleasepool` en `src/` (`engine/compositor.rs`, `engine/core.rs`, `engine/devices.rs`, `engine/browser.rs`, `engine/segment.rs`, `engine/video_encoder.rs`, `engine/media.rs`, `engine/gpu.rs`, `engine/enhanced.rs`, `engine/compositor/chat_feed.rs`, `engine/compositor/twitch_alerts.rs`, `i18n.rs`, `obs_import.rs`, `selftest.rs`, `ui/main_view.rs`)

**Interfaces:**
- Produces: `pub fn pool<R>(f: impl FnOnce() -> R) -> R` en `platform`. En macOS llama a `objc2::rc::autoreleasepool(|_| f())`; en el resto ejecuta `f()`.

- [ ] **Step 1:** Test `pool_returns_closure_value` en `crates/platform/src/lib.rs`: `assert_eq!(pool(|| 7), 7)`. Ejecutar y ver que falla (no existe).
- [ ] **Step 2:** Implementar `pool` con las dos variantes `cfg`.
- [ ] **Step 3:** Sustituir cada `objc2::rc::autoreleasepool(|_| X)` por `platform::pool(|| X)`; `media.rs` importa `platform::pool` en vez de `autoreleasepool`. Comprobar con `rg "autoreleasepool" src` que no queda ninguno.
- [ ] **Step 4:** `cargo test -p midulive-platform pool` pasa en Windows; `cargo test` pasa en macOS (autor).
- [ ] **Step 5:** Commit `refactor: usar platform::pool en lugar de autoreleasepool`.

### Task 4: Tipos neutros de fotograma y de sistema

Mayor riesgo para macOS: aquí sí cambia código existente.

**Files:**
- Create: `crates/platform/src/frame.rs`
- Modify: `engine/media.rs`, `engine/video_encoder.rs`, `engine/devices.rs`, `engine/capture.rs`, `engine/segment.rs`, `engine/recorder.rs`, `engine/core.rs`, `engine/sys.rs`, `engine/gpu.rs`, `engine/enhanced.rs`, `i18n.rs`, `main.rs`, `obs_import.rs`

**Interfaces:**
- Produces en `platform::frame`:
  - `enum PixelFormat { Bgra8, Nv12, Gray8 }` (sustituye a `kCVPixelFormatType_32BGRA`, `…420YpCbCr8BiPlanarVideoRange`, `…OneComponent8`).
  - `struct VideoFrame` (opaco; en macOS envuelve `CVPixelBuffer`, en Windows una textura D3D11) con `fn size(&self) -> (u32, u32)`, `fn format(&self) -> PixelFormat`, `fn pts(&self) -> Duration`.
  - `struct SampleBuffer` equivalente para vídeo/audio codificado (sustituye a `CMSampleBuffer` en `engine/media.rs` y `video_encoder.rs`).
- Produces en `platform`: `fn preferred_languages() -> Vec<String>`, `fn os_version() -> String`, `fn thermal_state() -> Thermal { Nominal, Fair, Serious, Critical }`, `fn run_event_loop()` (sustituye a `CFRunLoop::run()` en `main.rs`), `fn main_display_id() -> u32`.

- [ ] **Step 1:** Test en `src/i18n.rs`: `unknown_system_language_falls_back_to_english` — con `preferred_languages() == ["fr-FR"]` el idioma elegido es inglés. Ver fallo.
- [ ] **Step 2:** Definir `frame.rs` y las funciones de sistema en `platform`. La implementación de macOS es el código que hoy está en `src/` (se mueve a `platform::macos`, no se reescribe).
- [ ] **Step 3:** Sustituir los usos de `objc2_*` en los archivos listados hasta que `rg "objc2|dispatch2" src` no devuelva nada. `dispatch2::DispatchQueue` (`browser.rs`, `chat_feed.rs`) se reemplaza por `platform::spawn_background(qos, f)`.
- [ ] **Step 4:** Quitar `objc2*`, `dispatch2` del `Cargo.toml` raíz. `cargo test` pasa en macOS (autor); en Windows `cargo check` falla solo por módulos de `platform` sin backend (se arregla en la tarea 5).
- [ ] **Step 5:** Commit `refactor(engine): desacoplar el motor de objc2 con tipos neutros de platform`.

### Task 5: Backend de Windows con stubs y CI

**Files:**
- Create: `crates/platform/src/windows/{mod,capture,cam,audio,aac,vt,process,input,text,image,web,display}.rs`, `.github/workflows/ci.yml`
- Modify: `crates/platform/Cargo.toml`, `crates/platform/src/lib.rs`

**Interfaces:**
- Produces: para cada función/tipo que `src/` consume (`rg -o "platform::[a-z_]+(::[A-Za-z_]+)?" src | sort -u`), una versión en `windows/` con la misma firma. Los stubs devuelven `Err(Unsupported)` o vacío; las tareas 6-10 los sustituyen.

- [ ] **Step 1:** Añadir `[target.'cfg(windows)'.dependencies] windows = { version = "0.62", features = [...] }`; las features se añaden en cada tarea que las necesita.
- [ ] **Step 2:** Crear los módulos de `windows/` con stubs; `lib.rs` hace `#[cfg(windows)] pub use windows::*;`.
- [ ] **Step 3:** Sustituir `rustix` (`event`, `fs`) y cualquier `libc::` listado en la tarea 1 por equivalentes de `std` o de `windows`.
- [ ] **Step 4:** `cargo check` pasa en Windows.
- [ ] **Step 5:** `ci.yml`: jobs `macos-latest` y `windows-latest`, cada uno con `cargo check` y `cargo test --lib`. Verificar que `act`/push local no rompe el `release.yml` existente.
- [ ] **Step 6:** Commit `build(windows): backend de platform con stubs y CI en Windows`.

### Task 6: La app abre en Windows (UI, ajustes, red, sistema)

**Files:**
- Modify: `crates/platform/src/windows/{process,input,text,image,display}.rs`, `build.rs`, `vendor/gpui-pre` solo si no compila.
- Test: `crates/platform/src/windows/process.rs` (`#[cfg(test)]`), `src/config.rs`

**Interfaces:**
- Consumes: la API de la tarea 4.
- Produces: `process::{spawn_detached, set_thread_qos, ThreadQos, sysctl_string, sysctl_u64, phys_footprint, cpu_time_secs}` con la semántica de macOS, usando `CreateProcessW`, `SetThreadPriority`, `GetProcessMemoryInfo`, `GetProcessTimes`; `input::has_permission() -> bool` (siempre `true`); `image::{decode_image, write_png, rounded_rect}` y `text::{attributed, tabular_digits}` con DirectWrite/Direct2D (WIC para PNG).

- [ ] **Step 1:** Tests: `phys_footprint_is_nonzero`, `cpu_time_secs_is_monotonic` (dos lecturas, la segunda ≥ la primera), `spawn_detached_runs_command` (lanza `cmd /c exit 0`) en `#[cfg(windows)]`. Ver fallo contra los stubs.
- [ ] **Step 2:** Implementar `process.rs` e `input.rs` en `windows/`; pasar los tests.
- [ ] **Step 3:** Test `config_dir_handles_non_ascii_user` en `src/config.rs`: con `HOME`/`APPDATA` apuntando a `José Pérez`, guardar y leer la config. Ver cómo falla o pasa; arreglar rutas si falla (`dirs` ya es portable; revisar construcción manual de rutas y logs).
- [ ] **Step 4:** Implementar `image.rs` y `text.rs`; los chat en pantalla y alertas de Twitch dibujan por esta vía.
- [ ] **Step 5:** `cargo run` abre la ventana en Windows; comprobar a mano Ajustes, login de Twitch/YouTube, chat y que el idioma cae a inglés con otro idioma del sistema.
- [ ] **Step 6:** Commit `feat(windows): la app abre con UI, ajustes y sistema`.

### Task 7: Captura de pantalla, ventana y cámara

**Files:**
- Modify: `crates/platform/src/windows/{capture,cam,display}.rs`, `src/engine/devices.rs` solo si la API neutra lo exige.
- Test: `crates/platform/src/windows/capture.rs`

**Interfaces:**
- Consumes: `VideoFrame` de la tarea 4.
- Produces: `capture::{list_devices, default_device, fetch_shareable, CaptureSession, Device, permission, request_permission, USER_STOPPED, connected_device_id}` con las firmas de macOS. Pantalla/ventana con Windows.Graphics.Capture, cámara con Media Foundation `IMFSourceReader`.

- [ ] **Step 1:** Tests `list_devices_empty_without_camera_is_ok` (devuelve `Ok(vec![])`, no error), `fetch_shareable_lists_primary_display`, `closed_window_reports_user_stopped` (cerrar la ventana capturada emite `USER_STOPPED`, no pánico). Ver fallo.
- [ ] **Step 2:** Implementar enumeración y captura; las coordenadas de monitores aceptan valores negativos y se normalizan por escala de DPI.
- [ ] **Step 3:** Test `display_with_negative_origin_is_offset` en `display.rs`. Implementar.
- [ ] **Step 4:** Pasar tests; comprobar a mano captura de pantalla, ventana y cámara en la vista previa.
- [ ] **Step 5:** Commit `feat(windows): captura de pantalla, ventana y cámara`.

### Task 8: Audio y codificación

**Files:**
- Modify: `crates/platform/src/windows/{audio,aac,vt}.rs`, `src/engine/video_encoder.rs` solo si la API neutra lo exige.
- Test: `crates/platform/src/windows/vt.rs`

**Interfaces:**
- Produces: `aac::AacEncoder` (MFT AAC), micrófono por WASAPI, `vt::CompressionSession` renombrado en la API neutra como `VideoEncoderSession` con el `VideoEncoderConfig` de `video_encoder.rs`, usando el MFT H.264 de hardware.

- [ ] **Step 1:** Tests `encoder_falls_back_to_software_without_hardware` (forzando la ausencia de MFT de hardware, abre una sesión de software o devuelve un `Err` descriptivo, nunca pánico), `aac_encoder_outputs_adts_frames`, `no_microphone_yields_empty_list`. Ver fallo.
- [ ] **Step 2:** Implementar WASAPI y AAC.
- [ ] **Step 3:** Implementar el codificador H.264: elegir MFT con `MFTEnumEx` y `MFT_ENUM_FLAG_HARDWARE` primero y software después; configurar CBR y bitrate adaptativo igual que en macOS.
- [ ] **Step 4:** Pasar tests; emitir a un servidor RTMP local (`mediamtx`) y comprobar vídeo y audio con `ffplay` o VLC.
- [ ] **Step 5:** Commit `feat(windows): audio y codificación H.264 por hardware`.

### Task 9: Compositor en D3D11

**Files:**
- Modify: `crates/platform/src/windows/` (nuevo `gpu.rs` con el equivalente de `metal.rs`), `src/engine/compositor.rs`, `src/engine/gpu.rs`
- Create: `crates/platform/src/windows/shaders/*.hlsl`

**Interfaces:**
- Consumes: `VideoFrame`.
- Produces: `gpu::{Device, TextureCache, RenderPass}` con las operaciones que `compositor.rs` usa hoy de `metal::*` (`MetalTextureCache`, `private_texture`, `pass_color_attachment`, `pipeline_color_attachment`, `RenderEncoderExt`).

- [ ] **Step 1:** Antes de escribir código, hacer la lista exacta de operaciones Metal usadas: `rg "metal::" src crates/platform/src/macos | sort -u`, y escribirla en el comentario de módulo de `gpu.rs`.
- [ ] **Step 2:** Test `composite_two_layers_matches_reference`: componer una capa roja y otra azul semitransparente en 64×64 y comparar píxeles (±1) con valores precalculados. Ver fallo.
- [ ] **Step 3:** Implementar el equivalente con D3D11 y portar los shaders MSL a HLSL.
- [ ] **Step 4:** Pasar el test; la vista previa y el stream muestran las escenas correctas con dos monitores y escala 150 %.
- [ ] **Step 5:** Commit `feat(windows): compositor en D3D11`.

### Task 10: Grabación y fuentes web

**Files:**
- Modify: `crates/platform/src/windows/{av,web}.rs`, `src/engine/recorder.rs` solo si la API neutra lo exige.

**Interfaces:**
- Produces: `av::Asset` (escritura MP4 con `IMFSinkWriter`, sin segundo encode), `web::WebPage` con WebView2 renderizado a textura.

- [ ] **Step 1:** Tests `recording_is_playable_after_abrupt_stop` (cerrar el writer sin `finalize` y comprobar que el fichero abre) y `web_page_renders_solid_color` (página con fondo rojo → textura roja). Ver fallo.
- [ ] **Step 2:** Implementar ambos; WebView2 se documenta como requisito (viene en Windows 11 y en Windows 10 actualizado).
- [ ] **Step 3:** Pasar tests; grabar 1 min y abrirlo en el reproductor de Windows.
- [ ] **Step 4:** Commit `feat(windows): grabación a MP4 y fuentes web`.

### Task 11: Empaquetado, release y documentación

**Files:**
- Create: `scripts/bundle.ps1`
- Modify: `.github/workflows/release.yml`, `README.md`, `docs/DEVELOPMENT.md`, `docs/GUIDE.md`, `THIRD_PARTY_LICENSES.md` (con `scripts/licenses.sh`)

- [ ] **Step 1:** `bundle.ps1` compila en release y crea `dist/Midulive-<versión>-windows-x64.zip` con el `.exe`.
- [ ] **Step 2:** `release.yml`: job `windows-latest` que sube el `.zip` y su SHA-256 junto al de macOS.
- [ ] **Step 3:** README y DEVELOPMENT: requisitos y descarga para Windows; sin cambios en las cifras de rendimiento.
- [ ] **Step 4:** Regenerar `THIRD_PARTY_LICENSES.md`.
- [ ] **Step 5:** Commit `build(windows): empaquetado, release y docs`.

### Task 12: Descripción del PR

- [ ] **Step 1:** Redactar la descripción con: qué se probó en Windows (versión de Windows, GPU, codificador usado), qué debe probar el autor en macOS (emisión, grabación, captura, cámara), paridad parcial (sin fondo de cámara ni Enhanced Broadcasting), y las tareas 2 a 4 como las de mayor riesgo para macOS.
- [ ] **Step 2:** Abrir el PR contra `midudev/midulive` solo cuando el usuario lo confirme.

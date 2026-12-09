# Port de Midulive a Windows

Estado: borrador para aprobación. Issue upstream: midudev/midulive#1.

## Intención

Midulive solo corre en macOS 14+ con Apple Silicon. El issue #1 pide una versión nativa para Windows
con la misma función central: multistream, captura de pantalla/ventana/cámara, grabación, codificación
por hardware (NVENC, Quick Sync, AMF). Este trabajo es un único PR a upstream que añade ese soporte.

## Objetivos

- `cargo run --release` en Windows 10/11 x64 abre la app y emite por RTMP a varios destinos a la vez.
- Fuentes: pantalla, ventana, cámara, micrófono, imagen, vídeo, texto, cuenta atrás, chat en pantalla.
- Codificación H.264 por hardware vía Media Foundation (cubre NVENC, Quick Sync y AMF sin código por fabricante).
- Grabación a MP4 desde el mismo stream codificado (sin segundo encode), como en macOS.
- Twitch, YouTube, chat, ajustes, i18n y UI funcionan igual (son código portable sobre GPUI).
- Job de CI en Windows que compila y pasa los tests portables.
- La ruta de macOS no cambia de comportamiento.

## No objetivos

- Linux.
- Instalador y auto-actualización (el PR entrega un `.zip` con el `.exe`; instalador va aparte).
- Quitar el fondo de la cámara (Neural Engine/Vision) y Enhanced Broadcasting en la primera versión:
  se desactivan en Windows con el control oculto, no con error.
- Igualar las cifras de rendimiento del README frente a OBS.

## Anti-objetivos

- Romper o ralentizar macOS.
- Esparcir `cfg(target_os)` por `src/`: la aplicación sigue con `#![forbid(unsafe_code)]` y todo el `unsafe`
  nuevo vive en `crates/platform`.
- Añadir ffmpeg, Electron o Chromium.

## Restricciones

- Hoy no hay ningún `cfg(target_os)`. ~25 archivos de `src/` y todo `crates/platform` (~3.800 líneas) dependen
  de objc2/Metal/VideoToolbox.
- El pipeline de vídeo comparte buffers de GPU de extremo a extremo (captura → Metal → VideoToolbox).
  En Windows debe ser el equivalente: captura → textura D3D11 → compositor → codificador MF, sin pasar por CPU.
- GPUI (`vendor/gpui-pre`) ya declara backend de Windows; hay que comprobar que el parche del vendor compila ahí.
- Quien implementa trabaja en Windows y no puede ejecutar la app en macOS. El autor de upstream usa macOS y
  probará allí el PR; la revisión del código la hará una IA. Por eso el código de macOS solo se mueve, no se
  reescribe, y la descripción del PR indica qué se probó en Windows y qué debe probarse en macOS.
- Los PRs de upstream deben respetar `docs/DEVELOPMENT.md`, comentarios en español y commits convencionales.

## Enfoques considerados

- **A. Un solo PR con el port completo** (elegido por el usuario). Entrega todo junto; coste: revisión grande y
  riesgo de regresión en macOS difícil de ver.
- B. Serie de PRs pequeños (cfg + stubs → UI → captura/audio → encode). Más revisable; descartado por el usuario
  porque espera revisión asistida por IA.
- C. Prototipo desechable. Descartado: el objetivo es un PR mergeable.

Decisión: A. Para que el PR grande sea revisable, se organiza en commits separados por capa, en este orden,
cada uno compilando en macOS y Windows.

## Diseño

Decisiones tomadas por el implementador (no discutidas con el usuario):

1. **Estructura de `crates/platform`.** Los módulos actuales pasan a `src/macos/` sin cambiar su código y se
   reexportan con las mismas rutas bajo `cfg(target_os = "macos")`. Se añade `src/windows/` con el mismo
   conjunto de funciones públicas que la app usa. El contrato es el que ya consume `src/`; solo se extrae lo
   que `src/` realmente llama. Dependencias `objc2-*` pasan a `[target.'cfg(target_os = "macos")'.dependencies]`.
2. **Captura:** Windows.Graphics.Capture (pantalla y ventana), Media Foundation (cámara).
3. **Audio:** WASAPI (micrófono y, si aplica, loopback del sistema); AAC por el MFT de Media Foundation.
4. **Compositor:** capa sobre D3D11 con el mismo grafo de escena que hoy en Metal. Los shaders se reescriben
   en HLSL.
5. **Codificador:** MFT H.264 con aceleración por hardware; el mismo `VideoEncoderConfig` de `video_encoder.rs`.
6. **Web sources:** WebView2 en lugar de WKWebView, renderizado a textura.
7. **Credenciales/rutas:** `dirs` ya es portable; revisar `config.rs`, `logging.rs` y rutas de la app.
8. **Empaquetado:** `scripts/bundle.ps1` y un job de release para Windows que sube `Midulive-X.Y.Z-windows-x64.zip`.
9. **Documentación:** `README.md` y `docs/DEVELOPMENT.md` pasan a decir macOS y Windows.

## Orden de commits

1. Mover módulos macOS a `platform::macos` sin cambios de lógica; app sigue compilando en macOS.
2. Contrato común + stubs de Windows que compilan; CI de Windows.
3. App abre en Windows sin vídeo (UI, ajustes, Twitch/YouTube, chat, RTMP).
4. Captura y audio.
5. Compositor D3D11 y codificador MF; emisión real.
6. Grabación, web sources, empaquetado, docs.

## Riesgos

- Mayor riesgo: regresión en macOS al mover módulos (mitigado con commit 1 puramente mecánico y con la
  prueba manual del autor en macOS).
- Medida de rendimiento y de codificadores de AMD/Intel solo con el hardware de quien implementa.
- La primera versión puede tener paridad parcial; el PR debe decirlo en la descripción.

## Queda al implementador

Nombres exactos de módulos y funciones, crates de ayuda (`windows`, `wgpu` no, salvo que D3D11 directo
resulte inviable), formato del `.zip`, y qué hacer con las funciones de macOS sin equivalente (ocultar el control).

pub mod audio;
#[cfg(target_os = "macos")]
pub mod browser;
pub mod capture;
#[cfg(target_os = "macos")]
pub mod compositor;
#[cfg(not(target_os = "macos"))]
#[path = "windows/compositor.rs"]
pub mod compositor;
#[cfg(target_os = "macos")]
pub mod core;
#[cfg(not(target_os = "macos"))]
#[path = "windows/engine.rs"]
pub mod core;
#[cfg(target_os = "macos")]
pub mod devices;
#[cfg(not(target_os = "macos"))]
#[path = "windows/devices.rs"]
pub mod devices;
pub mod enhanced;
pub mod flv;
pub mod keyframe;
pub mod gpu;
#[cfg(target_os = "macos")]
pub mod media;
pub mod output;
#[cfg(target_os = "macos")]
pub mod recorder;
pub mod rtmp;
pub mod stats;
#[cfg(target_os = "macos")]
pub mod segment;
pub mod sys;
#[cfg(target_os = "macos")]
pub mod video_encoder;
pub mod voice;

pub use self::core::Engine;
pub use self::stats::{DestStats, FrameHealth, Stats};
pub use self::output::DestState;

#[cfg(target_os = "macos")]
use self::audio::AudioInput;
#[cfg(target_os = "macos")]
use self::capture::{CaptureKey, FrameSlot};
#[cfg(target_os = "macos")]
use crate::config::VideoSettings;
#[cfg(target_os = "macos")]
use std::any::Any;
#[cfg(target_os = "macos")]
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::sync::atomic::AtomicBool;

pub(super) fn frame_timings_enabled() -> bool {
    std::env::var_os("MIDULIVE_FRAME_TIMINGS").is_some_and(|v| v == "1")
}

#[cfg(target_os = "macos")]
/// Arranca la captura de vídeo para `key`. La sesión se detiene al soltar el valor devuelto.
/// `control` sólo se usa con vídeos: su audio y si se repite. `consuming` indica
/// si alguien usa los frames (las páginas web no se capturan si no).
pub fn start_capture(
    key: &CaptureKey,
    slot: Arc<FrameSlot>,
    video: &VideoSettings,
    control: Option<Arc<media::VideoControl>>,
    consuming: &Arc<AtomicBool>,
) -> Arc<dyn Any + Send + Sync> {
    use devices::{AvCapture, ScreenCapture, ScreenTarget};
    match key {
        CaptureKey::Display { display, cursor } => {
            let target = ScreenTarget::Display { display: display.clone(), cursor: *cursor };
            Arc::new(ScreenCapture::start(target, Some(slot), None, video, Some(consuming.clone())))
        }
        CaptureKey::Window(id) => {
            let target = ScreenTarget::Window(*id);
            Arc::new(ScreenCapture::start(target, Some(slot), None, video, Some(consuming.clone())))
        }
        CaptureKey::Camera(device) => {
            Arc::new(AvCapture::camera(device, slot, (video.height.min(video.width), video.fps), consuming.clone()))
        }
        CaptureKey::Video(path) => {
            Arc::new(media::VideoPlayer::start(path, slot, control.unwrap_or_default(), consuming.clone(), video.fps))
        }
        CaptureKey::Browser(source) => Arc::new(browser::BrowserCapture::start(source, slot, consuming.clone())),
    }
}

#[cfg(target_os = "macos")]
pub fn start_mic(device: Option<&str>, input: Arc<AudioInput>) -> Option<Arc<dyn Any + Send + Sync>> {
    Some(Arc::new(devices::AvCapture::microphone(device, input)))
}

#[cfg(target_os = "macos")]
pub fn start_system_audio(input: Arc<AudioInput>) -> Option<Arc<dyn Any + Send + Sync>> {
    let video = VideoSettings::default();
    Some(Arc::new(devices::ScreenCapture::start(devices::ScreenTarget::SystemAudio, None, Some(input), &video, None)))
}

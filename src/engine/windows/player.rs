//! Fuente de vídeo: decodifica un archivo con Media Foundation en un hilo propio y entrega cada
//! fotograma a su hora. El audio entra en el mezclador como una entrada más, al mismo reloj que la
//! imagen. Equivale a `media.rs` de macOS.

use crate::engine::audio::AudioInput;
use crate::engine::sys::PixelBuffer;
use platform::video_file::{Item, VideoFile};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Cuánto antes de su hora se entrega cada pista (el audio solo cabe unos 170 ms por delante).
const VIDEO_LEAD: Duration = Duration::from_millis(45);
const AUDIO_LEAD: Duration = Duration::from_millis(110);
/// Cuánto se decodifica por delante.
const MAX_VIDEO_QUEUED: usize = 6;
const MAX_AUDIO_QUEUED: Duration = Duration::from_millis(600);
const IDLE: Duration = Duration::from_millis(5);

/// Ajustes que cambian sin reiniciar la reproducción.
pub struct VideoControl {
    pub audio: Arc<AudioInput>,
    pub looping: AtomicBool,
}

impl Default for VideoControl {
    fn default() -> Self {
        Self { audio: Arc::new(AudioInput::default()), looping: AtomicBool::new(true) }
    }
}

/// Reproduce mientras existe; al soltarlo se detiene.
pub struct VideoPlayer {
    cancelled: Arc<AtomicBool>,
    control: Arc<VideoControl>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl VideoPlayer {
    /// `on_frame` recibe cada fotograma a su hora, desde el hilo de reproducción.
    pub fn start(path: &str, control: Arc<VideoControl>, on_frame: impl Fn(PixelBuffer) + Send + 'static) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        let (path, stop, ctl) = (path.to_owned(), cancelled.clone(), control.clone());
        let thread = std::thread::Builder::new()
            .name("midulive-video".into())
            .spawn(move || play(&path, &ctl, &stop, &on_frame))
            .map_err(|e| log::warn!("No se pudo arrancar el hilo de vídeo: {e}"))
            .ok();
        Self { cancelled, control, thread }
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.control.audio.clear();
    }
}

/// Lo ya decodificado que espera su hora.
#[derive(Default)]
struct Queues {
    video: VecDeque<(Instant, PixelBuffer)>,
    audio: VecDeque<(Instant, Vec<f32>)>,
}

impl Queues {
    fn audio_ahead(&self, now: Instant) -> Duration {
        self.audio.back().map_or(Duration::ZERO, |(at, samples)| {
            (*at + Duration::from_secs_f64((samples.len() / 2) as f64 / f64::from(platform::video_file::SAMPLE_RATE)))
                .saturating_duration_since(now)
        })
    }

    /// Entrega lo que ya toca.
    fn deliver(&mut self, now: Instant, control: &VideoControl, on_frame: &dyn Fn(PixelBuffer)) {
        // De los fotogramas vencidos solo se enseña el último.
        let mut due = None;
        while self.video.front().is_some_and(|(at, _)| *at <= now + VIDEO_LEAD) {
            due = self.video.pop_front().map(|(_, frame)| frame);
        }
        if let Some(frame) = due {
            on_frame(frame);
        }
        while self.audio.front().is_some_and(|(at, _)| *at <= now + AUDIO_LEAD) {
            if let Some((at, samples)) = self.audio.pop_front() {
                control.audio.push_interleaved(&samples, 2, Some(at));
            }
        }
    }
}

fn play(path: &str, control: &VideoControl, cancelled: &AtomicBool, on_frame: &dyn Fn(PixelBuffer)) {
    if path.is_empty() {
        return;
    }
    // Un disco externo que aún no se ha montado no deja la fuente vacía para siempre: se espera.
    let mut warned = false;
    while !std::path::Path::new(path).is_file() {
        if !warned {
            warned = true;
            log::warn!("Vídeo no encontrado: {path}; se esperará a que aparezca");
        }
        for _ in 0..20 {
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let mut file = match VideoFile::open(path) {
        Ok(file) => file,
        Err(e) => return log::warn!("No se pudo abrir el vídeo {path}: {e}"),
    };
    // La imagen y el audio llegan con una pequeña ventaja para que den tiempo a decodificar.
    let mut origin = Instant::now() + Duration::from_millis(150);
    let mut queues = Queues::default();
    // Dónde acaba la pasada: lo que declara el archivo o, si no, lo último que se leyó.
    let mut end_ns = file.duration_ns();
    let mut ended = false;
    while !cancelled.load(Ordering::Relaxed) {
        let now = Instant::now();
        queues.deliver(now, control, on_frame);
        if ended {
            if !queues.video.is_empty() || !queues.audio.is_empty() {
                std::thread::sleep(IDLE);
            } else if control.looping.load(Ordering::Relaxed) {
                // La siguiente pasada empieza donde acabó la anterior; si ya se pasó, ahora.
                origin = (origin + Duration::from_nanos(end_ns)).max(Instant::now());
                if let Err(e) = file.rewind() {
                    return log::warn!("{e}");
                }
                ended = false;
            } else {
                std::thread::sleep(Duration::from_millis(50));
            }
            continue;
        }
        if queues.video.len() >= MAX_VIDEO_QUEUED || queues.audio_ahead(now) > MAX_AUDIO_QUEUED {
            std::thread::sleep(IDLE);
            continue;
        }
        match file.read() {
            Ok(Item::Video(frame, ns)) => {
                end_ns = end_ns.max(ns + 33_000_000);
                queues.video.push_back((origin + Duration::from_nanos(ns), frame));
            }
            Ok(Item::Audio(samples, ns)) => {
                let length = (samples.len() / 2) as u64 * 1_000_000_000 / u64::from(platform::video_file::SAMPLE_RATE);
                end_ns = end_ns.max(ns + length);
                queues.audio.push_back((origin + Duration::from_nanos(ns), samples));
            }
            Ok(Item::End) => ended = true,
            Err(e) => return log::warn!("Vídeo {path}: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::AtomicUsize;

    fn clip(name: &str, seconds: u32) -> Option<std::path::PathBuf> {
        let path = std::env::temp_dir().join(format!("midulive-player-{name}-{}.mp4", std::process::id()));
        let status = Command::new("ffmpeg")
            .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", &format!("color=c=red:s=320x180:r=30:d={seconds}")])
            .args(["-f", "lavfi", "-i", &format!("sine=frequency=440:sample_rate=44100:duration={seconds}")])
            .args(["-pix_fmt", "yuv420p", "-c:v", "libx264", "-c:a", "aac", "-shortest"])
            .arg(&path)
            .status()
            .ok()?;
        status.success().then_some(path)
    }

    #[test]
    fn it_plays_frames_in_real_time_with_audio_and_stops_when_dropped() {
        let Some(path) = clip("play", 1) else { return };
        let control = Arc::new(VideoControl::default());
        control.looping.store(false, Ordering::Relaxed);
        let frames = Arc::new(AtomicUsize::new(0));
        let counter = frames.clone();
        let start = Instant::now();
        let player = VideoPlayer::start(path.to_str().unwrap(), control.clone(), move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
        });
        std::thread::sleep(Duration::from_millis(700));
        let so_far = frames.load(Ordering::Relaxed);
        assert!((8..=24).contains(&so_far), "a ritmo real, no de golpe: {so_far} tras {:?}", start.elapsed());
        assert!(control.audio.is_live(), "el audio entra en el mezclador");
        std::thread::sleep(Duration::from_millis(900));
        let all = frames.load(Ordering::Relaxed);
        assert!((25..=33).contains(&all), "el clip entero: {all}");
        drop(player);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(frames.load(Ordering::Relaxed), all, "soltarlo lo detiene");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_looping_video_keeps_producing_frames_after_its_end() {
        let Some(path) = clip("loop", 1) else { return };
        let control = Arc::new(VideoControl::default());
        let frames = Arc::new(AtomicUsize::new(0));
        let counter = frames.clone();
        let _player = VideoPlayer::start(path.to_str().unwrap(), control, move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
        });
        std::thread::sleep(Duration::from_millis(2600));
        assert!(frames.load(Ordering::Relaxed) > 50, "más de una pasada: {}", frames.load(Ordering::Relaxed));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_missing_file_waits_quietly_and_drop_does_not_hang() {
        let player = VideoPlayer::start("C:/no/existe.mp4", Arc::new(VideoControl::default()), |_| {});
        std::thread::sleep(Duration::from_millis(50));
        let start = Instant::now();
        drop(player);
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}

//! Emisión en Windows: un hilo de vídeo que toma el último fotograma de la escena, lo ajusta al
//! lienzo, lo codifica en H.264 (Media Foundation) y lo reparte, junto al AAC del mezclador, a los
//! destinos RTMP. Un solo lienzo (el principal) y sin composición: ver `Engine::preview_frame`.

use super::scale;
use crate::config::{Config, Destination, EncoderKind, H264Profile, RateControl};
use crate::engine::audio::Mixer;
use crate::engine::flv::{self, MediaPacket, StreamInfo};
use crate::engine::keyframe::{KeyframeNeed, KeyframeRequester};
use crate::engine::output::{BroadcastOptions, Broadcaster, Headers, OutputWorkers};
use crate::engine::recorder::Recorder;
use crate::engine::stats::{CanvasBitrate, DestStats, Stats};
use crate::engine::sys::{PixelBuffer, video_ticks};
use crate::i18n::tr;
use anyhow::{Result, anyhow};
use parking_lot::{Mutex, RwLock};
use platform::video::{EncoderConfig, H264Encoder, Profile};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// De dónde sale el fotograma de cada tick.
pub type FrameSource = Arc<dyn Fn() -> Option<PixelBuffer> + Send + Sync>;

/// Reparte los paquetes a los destinos y a la grabación. Lo comparten el hilo de vídeo y el del audio.
#[derive(Default)]
struct Sink {
    broadcaster: RwLock<Option<Broadcaster>>,
    recorder: RwLock<Option<Recorder>>,
    /// Las últimas cabeceras: las necesita un destino o una grabación que empiece más tarde.
    headers: Mutex<Headers>,
}

impl Sink {
    fn push(&self, pkt: &MediaPacket) {
        if pkt.header {
            self.headers.lock().update(pkt);
        }
        if let Some(b) = self.broadcaster.read().as_ref() {
            b.push(pkt);
        }
        if let Some(r) = self.recorder.read().as_ref() {
            r.push(pkt);
        }
    }
}

#[derive(Default)]
struct Counters {
    encoded: AtomicU64,
    failed: AtomicU64,
    /// Bitrate objetivo del codificador (no se ajusta en marcha todavía).
    kbps_target: AtomicU32,
}

pub struct Stream {
    sink: Arc<Sink>,
    workers: OutputWorkers,
    options: BroadcastOptions,
    info: StreamInfo,
    keyframe: KeyframeRequester,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    counters: Arc<Counters>,
    started: Instant,
    hardware: bool,
}

fn profile(p: H264Profile) -> Profile {
    match p {
        H264Profile::Baseline => Profile::Baseline,
        H264Profile::Main => Profile::Main,
        H264Profile::High => Profile::High,
    }
}

impl Stream {
    /// Abre el codificador y empieza a emitir a `destinations`.
    pub fn start(
        config: &Config,
        destinations: &[Destination],
        mixer: &Arc<Mixer>,
        workers: OutputWorkers,
        source: FrameSource,
    ) -> Result<Self> {
        let video = &config.video;
        let out = &config.output;
        // Los destinos limitan el bitrate de todos (como en macOS).
        let kbps = if destinations.is_empty() {
            config.canvas_bitrate(crate::config::Canvas::Main)
        } else {
            config.stream_bitrate(crate::config::Canvas::Main)
        };
        if out.encoder.is_hevc() {
            log::warn!("HEVC no está disponible en Windows todavía: se emite en H.264");
        }
        let encoder = H264Encoder::new(&EncoderConfig {
            width: video.width,
            height: video.height,
            fps: video.fps,
            bitrate_kbps: kbps,
            keyframe_sec: out.keyframe_interval_sec,
            profile: profile(out.profile),
            cbr: out.rate_control == RateControl::Cbr,
            prefer_hardware: out.encoder != EncoderKind::H264Software,
        })
        .map_err(|e| anyhow!("{}: {e}", tr("No se pudo abrir el codificador de vídeo", "Could not open the video encoder")))?;
        let hardware = encoder.is_hardware();

        let sink = Arc::new(Sink::default());
        let keyframe_flag = Arc::new(AtomicBool::new(true));
        let flag = keyframe_flag.clone();
        let keyframe: KeyframeRequester = Arc::new(move |_, _need: KeyframeNeed| flag.store(true, Ordering::Relaxed));
        let options = BroadcastOptions {
            hevc: false,
            auto_reconnect: out.auto_reconnect,
            max_reconnect_attempts: None,
            video_tracks: 1,
        };
        let info = StreamInfo {
            width: video.width,
            height: video.height,
            fps: video.fps,
            video_kbps: kbps,
            audio_kbps: out.audio_bitrate_kbps,
            hevc: false,
        };
        let headers = Headers { metadata: Some(flv::metadata_packet(&info)), ..Headers::default() };
        *sink.headers.lock() = headers.clone();
        if !destinations.is_empty() {
            *sink.broadcaster.write() =
                Some(Broadcaster::start(workers.clone(), destinations, options, headers, keyframe.clone()));
        }

        // El audio da el reloj de la sesión; el vídeo cuenta desde el mismo instante.
        let audio_sink = sink.clone();
        let started = mixer
            .start_encoding(out.audio_bitrate_kbps, Box::new(move |pkt| audio_sink.push(&pkt)))
            .inspect_err(|_| {
                if let Some(b) = sink.broadcaster.write().take() {
                    b.stop();
                }
            })?;
        for rate in destinations.iter().map(|d| d.platform.audio_rate()).filter(|r| *r != 48_000) {
            let rate_sink = sink.clone();
            if let Err(e) = mixer.add_rate(rate, out.audio_bitrate_kbps, Box::new(move |pkt| rate_sink.push(&pkt))) {
                log::warn!("Audio a {rate} Hz no disponible: {e:#}");
            }
        }

        let counters = Arc::new(Counters::default());
        counters.kbps_target.store(kbps, Ordering::Relaxed);
        let stop = Arc::new(AtomicBool::new(false));
        let worker = VideoLoop {
            encoder,
            sink: sink.clone(),
            source,
            stop: stop.clone(),
            keyframe: keyframe_flag,
            counters: counters.clone(),
            width: video.width as usize,
            height: video.height as usize,
            fps: video.fps,
            started,
        };
        let thread = std::thread::Builder::new()
            .name("midulive-video".into())
            .spawn(move || worker.run())
            .map_err(|e| anyhow!("{e}"))?;
        Ok(Self { sink, workers, options, info, keyframe, stop, thread: Some(thread), counters, started, hardware })
    }

    /// Hay destinos recibiendo.
    pub fn is_broadcasting(&self) -> bool {
        self.sink.broadcaster.read().is_some()
    }

    pub fn is_recording(&self) -> bool {
        self.sink.recorder.read().is_some()
    }

    /// Suma un destino, también en pleno directo o con solo una grabación en marcha.
    pub fn add(&self, dest: &Destination) {
        let mut guard = self.sink.broadcaster.write();
        let headers = self.sink.headers.lock().clone();
        let broadcaster = guard.get_or_insert_with(|| {
            Broadcaster::start(self.workers.clone(), &[], self.options, headers.clone(), self.keyframe.clone())
        });
        broadcaster.add(dest);
        broadcaster.adopt_headers(&headers);
    }

    /// Quita un destino. `true` si ya no queda nada que hacer (ni destinos ni grabación).
    pub fn remove(&self, id: u64) -> bool {
        let mut guard = self.sink.broadcaster.write();
        if let Some(b) = guard.as_mut() {
            b.remove(id);
            if b.is_empty()
                && let Some(b) = guard.take()
            {
                b.stop();
            }
        }
        guard.is_none() && !self.is_recording()
    }

    /// Deja de emitir a todos los destinos. `true` si no queda ni grabación.
    pub fn stop_broadcast(&self) -> bool {
        if let Some(b) = self.sink.broadcaster.write().take() {
            b.stop();
        }
        !self.is_recording()
    }

    /// Empieza a grabar un MP4 en `dir` con el mismo vídeo y audio que se emite.
    pub fn start_recording(&self, dir: &str) -> Result<PathBuf> {
        let mut guard = self.sink.recorder.write();
        if let Some(recorder) = guard.as_ref() {
            return Ok(recorder.path.clone());
        }
        let headers = self.sink.headers.lock().clone();
        let recorder = Recorder::start(dir, self.info.clone(), headers, self.keyframe.clone(), &self.workers)?;
        let path = recorder.path.clone();
        *guard = Some(recorder);
        drop(guard);
        // El MP4 empieza en un keyframe.
        (self.keyframe)(None, KeyframeNeed::Now);
        Ok(path)
    }

    /// Cierra la grabación. Devuelve el archivo y si ya no queda nada en marcha.
    pub fn stop_recording(&self) -> Option<(PathBuf, bool)> {
        // Al soltar el grabador se cierra su canal y su hilo remata el archivo.
        let recorder = self.sink.recorder.write().take()?;
        Some((recorder.path.clone(), !self.is_broadcasting()))
    }

    pub fn resync(&self, mixer: &Mixer) -> bool {
        let now = Instant::now();
        let cutoff = now.saturating_duration_since(self.started).as_millis() as u32;
        let requested = self.sink.broadcaster.read().as_ref().is_some_and(|b| b.resync(cutoff));
        if requested {
            mixer.resync(now);
        }
        requested
    }

    pub fn started(&self) -> Instant {
        self.started
    }

    pub fn fill_stats(&self, stats: &mut Stats, canvas: crate::config::Canvas) {
        stats.frames_encoded += self.counters.encoded.load(Ordering::Relaxed);
        stats.frames_failed += self.counters.failed.load(Ordering::Relaxed);
        let target = self.counters.kbps_target.load(Ordering::Relaxed);
        stats.bitrates.push(CanvasBitrate { canvas, current: target, target });
        if let Some(b) = self.sink.broadcaster.read().as_ref() {
            for status in b.statuses() {
                let kbps = status.kbps.load(Ordering::Relaxed);
                stats.total_kbps += kbps;
                stats.dests.push(DestStats {
                    id: status.id,
                    state: Some(status.state()),
                    kbps,
                    dropped_frames: status.dropped_frames.load(Ordering::Relaxed),
                    total_frames: status.total_frames.load(Ordering::Relaxed),
                });
            }
        }
    }

    pub fn is_hardware(&self) -> bool {
        self.hardware
    }

    /// Para el vídeo y cierra los destinos en segundo plano.
    pub fn stop(mut self, mixer: &Mixer) {
        mixer.stop_encoding();
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some(b) = self.sink.broadcaster.write().take() {
            b.stop();
        }
        self.sink.recorder.write().take();
    }
}

struct VideoLoop {
    encoder: H264Encoder,
    sink: Arc<Sink>,
    source: FrameSource,
    stop: Arc<AtomicBool>,
    keyframe: Arc<AtomicBool>,
    counters: Arc<Counters>,
    width: usize,
    height: usize,
    fps: u32,
    started: Instant,
}

/// Marca de tiempo en ms que nunca repite ni retrocede: tras un tirón del sistema dos
/// fotogramas pueden caer en el mismo milisegundo y el MP4/FLV exige DTS crecientes.
fn strictly_increasing(last: &mut Option<u64>, now_ms: u64) -> u64 {
    let ms = last.map_or(now_ms, |l| now_ms.max(l + 1));
    *last = Some(ms);
    ms
}

impl VideoLoop {
    fn run(mut self) {
        let mut last_tick = None;
        let mut last_pts = None;
        let mut sent_header = false;
        while !self.stop.load(Ordering::Relaxed) {
            let (index, _, next) = video_ticks(Instant::now(), self.fps);
            if last_tick == Some(index) {
                std::thread::sleep(next.saturating_duration_since(Instant::now()).min(Duration::from_millis(50)));
                continue;
            }
            last_tick = Some(index);
            let Some(frame) = (self.source)().and_then(|f| scale::fit(&f, self.width, self.height)) else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            if self.keyframe.swap(false, Ordering::Relaxed) {
                self.encoder.request_keyframe();
            }
            let pts_ms = strictly_increasing(&mut last_pts, Instant::now().saturating_duration_since(self.started).as_millis() as u64);
            match self.encoder.encode(&frame, pts_ms) {
                Ok(frames) => self.emit(frames, &mut sent_header),
                Err(e) => {
                    let failed = self.counters.failed.fetch_add(1, Ordering::Relaxed) + 1;
                    if failed.is_power_of_two() {
                        log::warn!("Error del codificador de vídeo ({failed}): {e}");
                    }
                }
            }
            std::thread::sleep(next.saturating_duration_since(Instant::now()).min(Duration::from_millis(50)));
        }
        if let Ok(frames) = self.encoder.flush() {
            self.emit(frames, &mut sent_header);
        }
    }

    fn emit(&self, frames: Vec<platform::video::EncodedFrame>, sent_header: &mut bool) {
        for frame in frames {
            if !*sent_header
                && let Some(config) = self.encoder.avcc_config()
            {
                self.sink.push(&flv::video_sequence_header_track(config, false, 0));
                *sent_header = true;
            }
            if !*sent_header {
                continue;
            }
            let ts = frame.pts_ms.min(u64::from(u32::MAX)) as u32;
            let packet = flv::video_frame_track(frame.nalus.len(), frame.keyframe, ts, 0, false, 0, |dst| {
                dst.extend_from_slice(&frame.nalus);
                true
            });
            if let Some(packet) = packet {
                self.counters.encoded.fetch_add(1, Ordering::Relaxed);
                self.sink.push(&packet);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::strictly_increasing;

    #[test]
    fn timestamps_never_repeat_or_go_back() {
        let mut last = None;
        let out: Vec<u64> = [10, 10, 11, 9, 50].into_iter().map(|t| strictly_increasing(&mut last, t)).collect();
        assert_eq!(out, [10, 11, 12, 13, 50]);
    }
}

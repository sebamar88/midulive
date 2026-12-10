//! Emisión en Windows: un hilo de vídeo que toma el último fotograma de la escena, lo ajusta al
//! lienzo, lo codifica en H.264 (Media Foundation) y lo reparte, junto al AAC del mezclador, a los
//! destinos RTMP. Un solo lienzo (el principal) y sin composición: ver `Engine::preview_frame`.

use super::scale;
use crate::config::{Config, Destination, EncoderKind, H264Profile, Platform, RateControl};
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

/// Un codificador de vídeo con su hilo y su reparto de paquetes.
struct Lane {
    sink: Arc<Sink>,
    keyframe: KeyframeRequester,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    counters: Arc<Counters>,
    hardware: bool,
}

impl Lane {
    fn stop(mut self) {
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

pub struct Stream {
    /// El vídeo común: grabación y todos los destinos salvo los de Twitch con alertas.
    main: Lane,
    /// Segundo codificador con las alertas de Twitch encima, solo para los destinos de Twitch.
    twitch: Mutex<Option<Lane>>,
    twitch_source: Option<FrameSource>,
    encoder: EncoderConfig,
    /// A qué sinks llega cada paquete de audio.
    audio: Arc<RwLock<Vec<Arc<Sink>>>>,
    mixer: Arc<Mixer>,
    /// Bitrate de vídeo objetivo, compartido con los hilos de vídeo: baja si llega un destino con tope menor.
    bitrate: Arc<AtomicU32>,
    workers: OutputWorkers,
    options: BroadcastOptions,
    info: StreamInfo,
    started: Instant,
    /// Desde cuándo se emite y desde cuándo se graba (para los relojes de la interfaz).
    broadcast_since: Mutex<Option<Instant>>,
    record_since: Mutex<Option<Instant>>,
}

fn profile(p: H264Profile) -> Profile {
    match p {
        H264Profile::Baseline => Profile::Baseline,
        H264Profile::Main => Profile::Main,
        H264Profile::High => Profile::High,
    }
}

fn open_encoder(config: &EncoderConfig) -> Result<H264Encoder> {
    let encoder = H264Encoder::new(config)
        .map_err(|e| anyhow!("{}: {e}", tr("No se pudo abrir el codificador de vídeo", "Could not open the video encoder")))?;
    if !encoder.uses_gpu_input() {
        log::warn!("El codificador de vídeo recibe los fotogramas por memoria: usa más CPU");
    }
    Ok(encoder)
}

/// Pone en marcha el hilo de vídeo de un codificador ya abierto.
fn spawn_lane(
    encoder: H264Encoder,
    config: &EncoderConfig,
    sink: Arc<Sink>,
    source: FrameSource,
    started: Instant,
    bitrate: Arc<AtomicU32>,
) -> Result<Lane> {
    let hardware = encoder.is_hardware();
    let keyframe_flag = Arc::new(AtomicBool::new(true));
    let flag = keyframe_flag.clone();
    let keyframe: KeyframeRequester = Arc::new(move |_, _need: KeyframeNeed| flag.store(true, Ordering::Relaxed));
    let counters = Arc::new(Counters::default());
    counters.kbps_target.store(config.bitrate_kbps, Ordering::Relaxed);
    let stop = Arc::new(AtomicBool::new(false));
    let worker = VideoLoop {
        encoder,
        sink: sink.clone(),
        source,
        stop: stop.clone(),
        keyframe: keyframe_flag,
        counters: counters.clone(),
        width: config.width as usize,
        height: config.height as usize,
        fps: config.fps,
        started,
        bitrate,
        applied_kbps: config.bitrate_kbps,
    };
    let thread = std::thread::Builder::new()
        .name("midulive-video".into())
        .spawn(move || worker.run())
        .map_err(|e| anyhow!("{e}"))?;
    Ok(Lane { sink, keyframe, stop, thread: Some(thread), counters, hardware })
}

impl Stream {
    /// Abre el codificador y empieza a emitir a `destinations`. Con `twitch_source` (el vídeo con las
    /// alertas de Twitch encima), los destinos de Twitch salen de un segundo codificador.
    pub fn start(
        config: &Config,
        destinations: &[Destination],
        mixer: &Arc<Mixer>,
        workers: OutputWorkers,
        source: FrameSource,
        twitch_source: Option<FrameSource>,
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
        let encoder_config = EncoderConfig {
            width: video.width,
            height: video.height,
            fps: video.fps,
            bitrate_kbps: kbps,
            keyframe_sec: out.keyframe_interval_sec,
            profile: profile(out.profile),
            cbr: out.rate_control == RateControl::Cbr,
            prefer_hardware: out.encoder != EncoderKind::H264Software,
        };
        let encoder = open_encoder(&encoder_config)?;

        let sink = Arc::new(Sink::default());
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
        let (twitch_dests, others): (Vec<_>, Vec<_>) =
            destinations.iter().cloned().partition(|d| twitch_source.is_some() && d.platform == Platform::Twitch);
        // El audio da el reloj de la sesión; el vídeo cuenta desde el mismo instante.
        let fanout = Arc::new(RwLock::new(vec![sink.clone()]));
        let audio_out = fanout.clone();
        let started = mixer
            .start_encoding(out.audio_bitrate_kbps, Box::new(move |pkt| push_all(&audio_out, &pkt)))
            .inspect_err(|_| {
                if let Some(b) = sink.broadcaster.write().take() {
                    b.stop();
                }
            })?;
        for rate in destinations.iter().map(|d| d.platform.audio_rate()).filter(|r| *r != 48_000) {
            let rate_out = fanout.clone();
            if let Err(e) = mixer.add_rate(rate, out.audio_bitrate_kbps, Box::new(move |pkt| push_all(&rate_out, &pkt))) {
                log::warn!("Audio a {rate} Hz no disponible: {e:#}");
            }
        }

        let bitrate = Arc::new(AtomicU32::new(kbps));
        let main = spawn_lane(encoder, &encoder_config, sink, source, started, bitrate.clone())?;
        if !others.is_empty() {
            let mut guard = main.sink.broadcaster.write();
            let broadcaster = guard.insert(Broadcaster::start(workers.clone(), &others, options, headers, main.keyframe.clone()));
            // El audio ya codifica: la cabecera AAC pudo salir antes de que hubiera a quién mandarla.
            let cached = main.sink.headers.lock().clone();
            broadcaster.adopt_headers(&cached);
        }
        let stream = Self {
            main,
            twitch: Mutex::new(None),
            twitch_source,
            encoder: encoder_config,
            audio: fanout,
            mixer: mixer.clone(),
            bitrate: bitrate.clone(),
            workers,
            options,
            info,
            started,
            broadcast_since: Mutex::new(None),
            record_since: Mutex::new(None),
        };
        for dest in &twitch_dests {
            stream.add(dest);
        }
        Ok(stream)
    }

    /// Hay destinos recibiendo.
    pub fn is_broadcasting(&self) -> bool {
        self.main.sink.broadcaster.read().is_some() || self.twitch.lock().as_ref().is_some_and(|l| l.sink.broadcaster.read().is_some())
    }

    pub fn is_recording(&self) -> bool {
        self.main.sink.recorder.read().is_some()
    }

    /// Abre el segundo codificador (el de Twitch) si hace falta y lo devuelve.
    fn twitch_lane<'a>(&self, slot: &'a mut Option<Lane>) -> Option<&'a Lane> {
        if slot.is_none() {
            let source = self.twitch_source.clone()?;
            let config = EncoderConfig { bitrate_kbps: self.bitrate.load(Ordering::Relaxed), ..self.encoder.clone() };
            let lane = open_encoder(&config)
                .and_then(|encoder| {
                    let sink = Arc::new(Sink::default());
                    spawn_lane(encoder, &config, sink, source, self.started, self.bitrate.clone())
                })
                .inspect_err(|e| log::warn!("Alertas de Twitch no disponibles en la emisión: {e:#}"))
                .ok()?;
            // Los destinos que lleguen más tarde necesitan los metadatos y el audio ya enviados. Con el
            // cerrojo de escritura puesto no se reparte audio entre la copia y el alta.
            let mut audio = self.audio.write();
            {
                let main = self.main.sink.headers.lock();
                let mut own = lane.sink.headers.lock();
                own.metadata = main.metadata.clone();
                own.audio = main.audio.clone();
            }
            audio.push(lane.sink.clone());
            drop(audio);
            *slot = Some(lane);
        }
        slot.as_ref()
    }

    /// Suma un destino, también en pleno directo o con solo una grabación en marcha.
    pub fn add(&self, dest: &Destination) {
        // Todos los destinos reciben el mismo vídeo: manda el tope más bajo.
        let cap = dest.platform.max_bitrate_kbps();
        if self.bitrate.fetch_min(cap, Ordering::Relaxed) > cap {
            log::info!("Bitrate de vídeo a {cap} kbps por el tope de {}", dest.name);
        }
        let rate = dest.platform.audio_rate();
        if rate != 48_000 {
            let audio = self.audio.clone();
            if let Err(e) = self.mixer.add_rate(rate, self.info.audio_kbps, Box::new(move |pkt| push_all(&audio, &pkt))) {
                log::warn!("Audio a {rate} Hz no disponible: {e:#}");
            }
        }
        let mut twitch = self.twitch.lock();
        let lane = if dest.platform == Platform::Twitch && self.twitch_source.is_some() {
            self.twitch_lane(&mut twitch).unwrap_or(&self.main)
        } else {
            &self.main
        };
        let mut guard = lane.sink.broadcaster.write();
        let headers = lane.sink.headers.lock().clone();
        let broadcaster = guard.get_or_insert_with(|| {
            Broadcaster::start(self.workers.clone(), &[], self.options, headers.clone(), lane.keyframe.clone())
        });
        broadcaster.add(dest);
        broadcaster.adopt_headers(&headers);
        drop(guard);
        self.broadcast_since.lock().get_or_insert_with(Instant::now);
    }

    /// Quita un destino. `true` si ya no queda nada que hacer (ni destinos ni grabación).
    pub fn remove(&self, id: u64) -> bool {
        let mut twitch = self.twitch.lock();
        for lane in twitch.iter().chain(Some(&self.main)) {
            let mut guard = lane.sink.broadcaster.write();
            if let Some(b) = guard.as_mut() {
                b.remove(id);
                if b.is_empty()
                    && let Some(b) = guard.take()
                {
                    b.stop();
                }
            }
        }
        if twitch.as_ref().is_some_and(|l| l.sink.broadcaster.read().is_none()) {
            self.close_twitch(twitch.take());
        }
        drop(twitch);
        if !self.is_broadcasting() {
            *self.broadcast_since.lock() = None;
        }
        !self.is_broadcasting() && !self.is_recording()
    }

    fn close_twitch(&self, lane: Option<Lane>) {
        if let Some(lane) = lane {
            self.audio.write().retain(|s| !Arc::ptr_eq(s, &lane.sink));
            lane.stop();
        }
    }

    /// Deja de emitir a todos los destinos. `true` si no queda ni grabación.
    pub fn stop_broadcast(&self) -> bool {
        if let Some(b) = self.main.sink.broadcaster.write().take() {
            b.stop();
        }
        let lane = self.twitch.lock().take();
        self.close_twitch(lane);
        *self.broadcast_since.lock() = None;
        !self.is_recording()
    }

    /// Empieza a grabar un MP4 en `dir` con el mismo vídeo y audio que se emite.
    pub fn start_recording(&self, dir: &str) -> Result<PathBuf> {
        let mut guard = self.main.sink.recorder.write();
        if let Some(recorder) = guard.as_ref() {
            return Ok(recorder.path.clone());
        }
        let headers = self.main.sink.headers.lock().clone();
        let recorder = Recorder::start(dir, self.info.clone(), headers, self.main.keyframe.clone(), &self.workers)?;
        let path = recorder.path.clone();
        *guard = Some(recorder);
        drop(guard);
        *self.record_since.lock() = Some(Instant::now());
        // El MP4 empieza en un keyframe.
        (self.main.keyframe)(None, KeyframeNeed::Now);
        Ok(path)
    }

    /// Cierra la grabación. Devuelve el archivo y si ya no queda nada en marcha.
    pub fn stop_recording(&self) -> Option<(PathBuf, bool)> {
        // Al soltar el grabador se cierra su canal y su hilo remata el archivo.
        let recorder = self.main.sink.recorder.write().take()?;
        *self.record_since.lock() = None;
        Some((recorder.path.clone(), !self.is_broadcasting()))
    }

    pub fn resync(&self, mixer: &Mixer) -> bool {
        let now = Instant::now();
        let cutoff = now.saturating_duration_since(self.started).as_millis() as u32;
        let mut requested = self.main.sink.broadcaster.read().as_ref().is_some_and(|b| b.resync(cutoff));
        if let Some(lane) = self.twitch.lock().as_ref() {
            requested |= lane.sink.broadcaster.read().as_ref().is_some_and(|b| b.resync(cutoff));
        }
        if requested {
            mixer.resync(now);
        }
        requested
    }

    pub fn started(&self) -> Instant {
        self.started
    }

    pub fn fill_stats(&self, stats: &mut Stats, canvas: crate::config::Canvas) {
        stats.stream_secs = self.broadcast_since.lock().map_or(0, |t| t.elapsed().as_secs());
        if let Some(since) = *self.record_since.lock() {
            stats.recording = true;
            stats.record_secs = since.elapsed().as_secs();
            if let Some(r) = self.main.sink.recorder.read().as_ref() {
                stats.record_bytes = r.bytes.load(Ordering::Relaxed);
                stats.record_error = r.error.lock().clone();
            }
        }
        let twitch = self.twitch.lock();
        for lane in std::iter::once(&self.main).chain(twitch.as_ref()) {
            stats.frames_encoded += lane.counters.encoded.load(Ordering::Relaxed);
            stats.frames_failed += lane.counters.failed.load(Ordering::Relaxed);
            if std::ptr::eq(lane, &self.main) {
                let target = lane.counters.kbps_target.load(Ordering::Relaxed);
                stats.bitrates.push(CanvasBitrate { canvas, current: target, target });
            }
            if let Some(b) = lane.sink.broadcaster.read().as_ref() {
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
    }

    pub fn is_hardware(&self) -> bool {
        self.main.hardware
    }

    /// Para el vídeo y cierra los destinos en segundo plano.
    pub fn stop(self, mixer: &Mixer) {
        mixer.stop_encoding();
        let lane = self.twitch.lock().take();
        if let Some(lane) = lane {
            lane.stop();
        }
        self.main.stop();
    }
}

fn push_all(sinks: &RwLock<Vec<Arc<Sink>>>, pkt: &MediaPacket) {
    for sink in sinks.read().iter() {
        sink.push(pkt);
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
    bitrate: Arc<AtomicU32>,
    applied_kbps: u32,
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
            let wanted = self.bitrate.load(Ordering::Relaxed);
            if wanted != self.applied_kbps {
                self.encoder.set_bitrate(wanted);
                self.applied_kbps = wanted;
                self.counters.kbps_target.store(wanted, Ordering::Relaxed);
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

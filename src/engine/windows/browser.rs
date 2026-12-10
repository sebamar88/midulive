//! Fuente de navegador: una página web (WebView2) fuera de pantalla de la que se piden instantáneas
//! PNG a los fps de la fuente. Equivale a `browser.rs` de macOS.
//!
//! Se pide una instantánea cada vez, como mucho. Si la página muere, se cuelga o deja de dibujarse,
//! se rehace tras una espera que se duplica mientras siga sin dibujar nada.

use super::scale;
use crate::config::BrowserSource;
use crate::engine::sys::PixelBuffer;
use parking_lot::Mutex;
use platform::web::WebPage;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Una instantánea que no termina en este tiempo: la página está colgada.
const SNAPSHOT_STUCK: Duration = Duration::from_secs(5);
/// Segundos seguidos de instantáneas fallidas tras los que se rehace la página.
const FAILING_SECS: u64 = 3;
const RECREATE_EVERY: Duration = Duration::from_secs(10);
const RECREATE_MAX: Duration = Duration::from_secs(300);

/// Lo que comparten la página vigente y el reloj; cada apertura crea el suyo.
#[derive(Clone)]
struct Health {
    busy: Arc<AtomicBool>,
    failures: Arc<AtomicU32>,
    drawn: Arc<AtomicU64>,
}

/// Sesión de captura de una página. Al soltarla se cierra.
pub struct BrowserCapture {
    stop: Arc<AtomicBool>,
}

impl BrowserCapture {
    pub fn start(source: &BrowserSource, on_frame: impl Fn(PixelBuffer) + Send + Sync + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (source, flag) = (source.clone(), stop.clone());
        let on_frame = Arc::new(on_frame);
        let spawned = std::thread::Builder::new().name("midulive-browser".into()).spawn(move || run(&source, &flag, on_frame));
        if let Err(e) = spawned {
            log::warn!("No se pudo crear el hilo de la fuente de navegador: {e}");
        }
        Self { stop }
    }
}

impl Drop for BrowserCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Sólo el servidor de una URL: las de los overlays llevan su clave en la ruta o en los parámetros.
fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or_default()
}

/// JavaScript que añade `css` a la página como hoja de estilos.
fn css_script(css: &str) -> String {
    let literal = serde_json::to_string(css).unwrap_or_else(|_| "\"\"".into());
    format!(
        "var s=document.createElement('style');s.textContent={literal};\
         (document.head||document.documentElement).appendChild(s);"
    )
}

/// PNG con alfa recto → BGRA recto del tamaño de la fuente.
fn decode(png: &[u8], size: (u32, u32)) -> Option<PixelBuffer> {
    let rgba = image::load_from_memory_with_format(png, image::ImageFormat::Png).ok()?.into_rgba8();
    let (w, h) = (rgba.width() as usize, rgba.height() as usize);
    let mut data = rgba.into_raw();
    for px in data.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    let frame = PixelBuffer::from_bgra(w, h, w * 4, data)?;
    if (w, h) == (size.0 as usize, size.1 as usize) { Some(frame) } else { scale::fit(&frame, size.0 as usize, size.1 as usize) }
}

fn open(source: &BrowserSource, health: &Health, on_frame: Arc<dyn Fn(PixelBuffer) + Send + Sync>) -> Option<WebPage> {
    let url = source.resolved_url()?;
    let size = (source.width.clamp(16, 4096), source.height.clamp(16, 4096));
    let script = (!source.css.trim().is_empty()).then(|| css_script(&source.css));
    let data_dir = dirs::data_local_dir()?.join("Midulive").join("WebView2");
    let (health, last) = (health.clone(), Mutex::new(Vec::<u8>::new()));
    let page = WebPage::open(size, &data_dir, script.as_deref(), move |png| {
        let Some(png) = png else {
            health.failures.fetch_add(1, Ordering::Relaxed);
            health.busy.store(false, Ordering::Release);
            return;
        };
        health.failures.store(0, Ordering::Relaxed);
        health.drawn.fetch_add(1, Ordering::Relaxed);
        // Una página quieta da el mismo PNG: no se publica y el compositor no recompone por ella.
        let mut last = last.lock();
        if *last != png
            && let Some(frame) = decode(&png, size)
        {
            on_frame(frame);
            *last = png;
        }
        health.busy.store(false, Ordering::Release);
    })?;
    page.load(&url);
    Some(page)
}

/// Espera antes de rehacer la página. Si murió tras haber dibujado algo, enseguida; si no ha dibujado
/// nunca (sin runtime de WebView2, URL que no abre), con la espera creciente.
fn cooldown(crashed: bool, drew_since_reopen: bool, wait: Duration) -> Duration {
    if crashed && drew_since_reopen { Duration::from_secs(2) } else { wait }
}

fn run(source: &BrowserSource, stop: &AtomicBool, on_frame: Arc<dyn Fn(PixelBuffer) + Send + Sync>) {
    if source.resolved_url().is_none() {
        // Sin URL no hay nada que abrir: no se reintenta.
        return;
    }
    let fps = u64::from(source.fps.clamp(1, 60));
    let interval = Duration::from_nanos(1_000_000_000 / fps);
    let drawn = Arc::new(AtomicU64::new(0));
    let new_health = || Health { busy: Arc::default(), failures: Arc::default(), drawn: drawn.clone() };
    let mut health = new_health();
    let mut page = open(source, &health, on_frame.clone());
    let (mut next, mut requested_at) = (Instant::now(), Instant::now());
    let mut recreated_at: Option<Instant> = None;
    let (mut wait, mut drawn_then) = (RECREATE_EVERY, 0);
    while !stop.load(Ordering::Relaxed) {
        next += interval;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now;
        }
        let now = Instant::now();
        let crashed = page.as_ref().is_none_or(|p| p.terminated_flag().load(Ordering::Acquire));
        let stuck = health.busy.load(Ordering::Acquire) && now.saturating_duration_since(requested_at) >= SNAPSHOT_STUCK;
        let failing = u64::from(health.failures.load(Ordering::Relaxed)) >= FAILING_SECS * fps;
        let drawn_now = drawn.load(Ordering::Relaxed);
        let cooldown = cooldown(crashed, drawn_now > drawn_then, wait);
        if (crashed || stuck || failing) && recreated_at.is_none_or(|t| now.saturating_duration_since(t) >= cooldown) {
            wait = if recreated_at.is_some() && drawn_now == drawn_then { (wait * 2).min(RECREATE_MAX) } else { RECREATE_EVERY };
            drawn_then = drawn_now;
            recreated_at = Some(now);
            requested_at = now;
            let why = if crashed { "cerró su proceso web" } else if stuck { "no responde" } else { "dejó de dibujarse" };
            log::warn!("La fuente de navegador de {} {why}: se vuelve a abrir", host_of(&source.url));
            drop(page.take());
            health = new_health();
            page = open(source, &health, on_frame.clone());
            continue;
        }
        let Some(page) = &page else { continue };
        // Una instantánea en curso como mucho.
        if health.busy.swap(true, Ordering::AcqRel) {
            continue;
        }
        requested_at = now;
        page.snapshot();
    }
}

#[cfg(test)]
mod tests {
    use super::{cooldown, css_script, host_of};
    use std::time::Duration;

    #[test]
    fn a_page_that_never_draws_backs_off_instead_of_reopening_every_two_seconds() {
        let wait = Duration::from_secs(40);
        assert_eq!(cooldown(true, false, wait), wait, "nunca dibujó: espera creciente");
        assert_eq!(cooldown(true, true, wait), Duration::from_secs(2), "murió tras dibujar: enseguida");
    }

    #[test]
    fn logs_never_keep_an_overlay_key() {
        assert_eq!(host_of("https://streamlabs.com/alert-box/v3/SECRET?x=1"), "streamlabs.com");
        assert_eq!(host_of("localhost:3000/overlay#k"), "localhost:3000");
    }

    #[test]
    fn css_is_escaped_as_a_js_string() {
        let js = css_script("body { content: \"</style>\" }\n");
        assert!(js.contains(r#"s.textContent="body { content: \"</style>\" }\n""#), "{js}");
    }
}

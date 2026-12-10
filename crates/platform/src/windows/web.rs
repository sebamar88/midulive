//! Páginas web con WebView2 (Edge/Chromium) en una ventana fuera de pantalla, de la que se toman
//! instantáneas PNG. Todo lo que toca WebView2 ocurre en un hilo propio con su bucle de mensajes (STA);
//! los demás hilos le mandan órdenes por un canal y lo despiertan con un mensaje de hilo.
//!
//! Hace falta el runtime de WebView2: viene con Windows 11 y con Edge. Sin él la página no se abre y
//! `terminated_flag` queda activo.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::Arc;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG, COREWEBVIEW2_COLOR, CreateCoreWebView2EnvironmentWithOptions,
    ICoreWebView2, ICoreWebView2Controller, ICoreWebView2Controller2, ICoreWebView2Controller3,
};
use webview2_com::{
    AddScriptToExecuteOnDocumentCreatedCompletedHandler, CapturePreviewCompletedHandler,
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler, ProcessFailedEventHandler,
};
use windows::Win32::Foundation::{HWND, RECT, WPARAM, LPARAM};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize, IStream, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
    SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage, WM_APP, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{PCWSTR, w};

enum Command {
    Load(String),
    Snapshot,
    Awake(bool),
    Close,
}

/// Una página abierta. Al soltarla se cierra.
pub struct WebPage {
    commands: Sender<Command>,
    thread_id: u32,
    terminated: Arc<AtomicBool>,
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

impl WebPage {
    /// Abre una página de `size` píxeles CSS con fondo transparente. `script` se ejecuta en cada
    /// documento cuando termina de cargar. `on_snapshot` recibe cada PNG pedido con `snapshot` (o
    /// `None` si falló), desde el hilo de la página. `data_dir` guarda el perfil del navegador.
    pub fn open(
        size: (u32, u32),
        data_dir: &Path,
        script: Option<&str>,
        on_snapshot: impl Fn(Option<Vec<u8>>) + Send + Sync + 'static,
    ) -> Option<Self> {
        let (commands, inbox) = channel();
        let (ready, started) = channel();
        let terminated = Arc::new(AtomicBool::new(false));
        let (flag, data_dir, script) = (terminated.clone(), data_dir.to_owned(), script.map(str::to_owned));
        std::thread::Builder::new()
            .name("midulive-webview".into())
            .spawn(move || {
                // SAFETY: crea la cola de mensajes del hilo antes de avisar de su id; COM en este hilo.
                let thread_id = unsafe {
                    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                    let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
                    GetCurrentThreadId()
                };
                let _ = ready.send(thread_id);
                if let Err(e) = run(size, &data_dir, script.as_deref(), &inbox, &flag, on_snapshot) {
                    log::warn!("No se pudo abrir la página web (¿falta el runtime de WebView2?): {e}");
                }
                flag.store(true, Ordering::Release);
                // SAFETY: cierra el COM abierto arriba.
                unsafe { CoUninitialize() };
            })
            .ok()?;
        let thread_id = started.recv().ok()?;
        Some(Self { commands, thread_id, terminated })
    }

    fn send(&self, command: Command) {
        if self.commands.send(command).is_ok() {
            // SAFETY: el hilo ya tiene cola de mensajes; si ha terminado, la llamada falla sin más.
            let _ = unsafe { PostThreadMessageW(self.thread_id, WM_APP, WPARAM(0), LPARAM(0)) };
        }
    }

    /// El proceso del navegador murió o la página no se pudo abrir.
    pub fn terminated_flag(&self) -> Arc<AtomicBool> {
        self.terminated.clone()
    }

    pub fn load(&self, url: &str) {
        self.send(Command::Load(url.to_owned()));
    }

    /// Pide una instantánea; llega a `on_snapshot`.
    pub fn snapshot(&self) {
        self.send(Command::Snapshot);
    }

    /// Una página dormida no dibuja ni gasta CPU.
    pub fn set_awake(&self, awake: bool) {
        self.send(Command::Awake(awake));
    }
}

impl Drop for WebPage {
    fn drop(&mut self) {
        self.send(Command::Close);
    }
}

type Done = windows::core::Result<()>;

fn run(
    (width, height): (u32, u32),
    data_dir: &Path,
    script: Option<&str>,
    inbox: &Receiver<Command>,
    terminated: &Arc<AtomicBool>,
    on_snapshot: impl Fn(Option<Vec<u8>>) + Send + Sync + 'static,
) -> Result<(), String> {
    let err = |what: &'static str| move |e: webview2_com::Error| format!("{what}: {e}");
    let (w_px, h_px) = (width.min(i32::MAX as u32) as i32, height.min(i32::MAX as u32) as i32);
    // SAFETY: ventana propia de la clase predefinida «STATIC», fuera de pantalla y sin foco; se destruye al cerrar.
    let host: HWND = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("STATIC"),
            w!("Midulive web"),
            WS_POPUP,
            -32000,
            -32000,
            w_px,
            h_px,
            None,
            None,
            None,
            None,
        )
    }
    .map_err(|e| e.to_string())?;
    // SAFETY: la ventana es nuestra.
    let _ = unsafe { ShowWindow(host, SW_SHOWNOACTIVATE) };

    let result = (|| {
        std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
        let data = wide(&data_dir.to_string_lossy());
        let environment = {
            let out = std::rc::Rc::new(std::cell::RefCell::new(None));
            let slot = out.clone();
            CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
                // SAFETY: `data` vive hasta que termina la llamada; el manejador lo libera WebView2.
                Box::new(move |handler| unsafe {
                    CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), PCWSTR(data.as_ptr()), None, &handler)
                        .map_err(webview2_com::Error::WindowsError)
                }),
                Box::new(move |code, environment| -> Done {
                    code?;
                    *slot.borrow_mut() = environment;
                    Ok(())
                }),
            )
            .map_err(err("entorno"))?;
            out.take().ok_or("sin entorno")?
        };
        let controller = {
            let out = std::rc::Rc::new(std::cell::RefCell::new(None));
            let slot = out.clone();
            CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
                // SAFETY: `host` es una ventana viva de este hilo.
                Box::new(move |handler| unsafe {
                    environment.CreateCoreWebView2Controller(host, &handler).map_err(webview2_com::Error::WindowsError)
                }),
                Box::new(move |code, controller| -> Done {
                    code?;
                    *slot.borrow_mut() = controller;
                    Ok(())
                }),
            )
            .map_err(err("controlador"))?;
            out.take().ok_or("sin controlador")?
        };
        // SAFETY: llamadas COM sobre objetos vivos de este hilo.
        let webview: ICoreWebView2 = unsafe {
            controller.SetBounds(RECT { left: 0, top: 0, right: w_px, bottom: h_px }).map_err(|e| e.to_string())?;
            let _ = controller.SetIsVisible(true);
            if let Ok(c2) = windows::core::Interface::cast::<ICoreWebView2Controller2>(&controller) {
                let _ = c2.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR { A: 0, R: 0, G: 0, B: 0 });
            }
            // Un píxel CSS es un píxel de la imagen, sea cual sea la escala de la pantalla.
            if let Ok(c3) = windows::core::Interface::cast::<ICoreWebView2Controller3>(&controller) {
                let _ = c3.SetShouldDetectMonitorScaleChanges(false);
                let _ = c3.SetRasterizationScale(1.0);
            }
            let webview = controller.CoreWebView2().map_err(|e| e.to_string())?;
            if let Ok(settings) = webview.Settings() {
                let _ = settings.SetAreDefaultContextMenusEnabled(false);
                let _ = settings.SetAreDevToolsEnabled(false);
                let _ = settings.SetIsStatusBarEnabled(false);
                let _ = settings.SetIsZoomControlEnabled(false);
            }
            webview
        };
        let failed = terminated.clone();
        let mut token = Default::default();
        // SAFETY: el manejador vive mientras la página; sólo marca una bandera.
        unsafe {
            let handler = ProcessFailedEventHandler::create(Box::new(move |_, _| {
                failed.store(true, Ordering::Release);
                Ok(())
            }));
            let _ = webview.add_ProcessFailed(&handler, &mut token);
        }
        if let Some(script) = script {
            let wrapped = wide(&format!("document.addEventListener('DOMContentLoaded',function(){{{script}}});"));
            // SAFETY: el texto vive hasta que vuelve la llamada; WebView2 lo copia.
            let _ = unsafe {
                webview.AddScriptToExecuteOnDocumentCreated(
                    PCWSTR(wrapped.as_ptr()),
                    &AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(()))),
                )
            };
        }
        message_loop(&controller, &webview, inbox, on_snapshot);
        Ok::<(), String>(())
    })();
    // SAFETY: la ventana es nuestra y ya no hay controlador que la use.
    let _ = unsafe { DestroyWindow(host) };
    result
}

/// Atiende órdenes y mensajes de Windows hasta `Close`.
fn message_loop(
    controller: &ICoreWebView2Controller,
    webview: &ICoreWebView2,
    inbox: &Receiver<Command>,
    on_snapshot: impl Fn(Option<Vec<u8>>) + Send + Sync + 'static,
) {
    let on_snapshot = Arc::new(on_snapshot);
    let mut msg = MSG::default();
    loop {
        while let Ok(command) = inbox.try_recv() {
            match command {
                Command::Load(url) => {
                    let url = wide(&url);
                    // SAFETY: el texto vive durante la llamada.
                    let _ = unsafe { webview.Navigate(PCWSTR(url.as_ptr())) };
                }
                Command::Awake(awake) => {
                    // SAFETY: llamada COM sobre un controlador vivo de este hilo.
                    let _ = unsafe { controller.SetIsVisible(awake) };
                }
                Command::Snapshot => snapshot(webview, on_snapshot.clone()),
                Command::Close => {
                    // SAFETY: cierra el controlador una sola vez, al terminar.
                    let _ = unsafe { controller.Close() };
                    return;
                }
            }
        }
        // SAFETY: bucle de mensajes estándar del hilo.
        let got = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if got.0 <= 0 {
            return;
        }
        if msg.message == WM_APP && msg.hwnd.0.is_null() {
            continue;
        }
        // SAFETY: mensaje recién leído.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn snapshot(webview: &ICoreWebView2, on_snapshot: Arc<impl Fn(Option<Vec<u8>>) + Send + Sync + 'static>) {
    // SAFETY: flujo en memoria nuevo; WebView2 lo llena y el manejador lo lee en este mismo hilo.
    let stream = unsafe { SHCreateMemStream(None) };
    let Some(stream) = stream else {
        on_snapshot(None);
        return;
    };
    let reader = stream.clone();
    let done = on_snapshot.clone();
    let handler = CapturePreviewCompletedHandler::create(Box::new(move |code| {
        done(code.ok().and_then(|()| read_all(&reader)));
        Ok(())
    }));
    // SAFETY: `stream` y `handler` viven hasta que WebView2 termina.
    if unsafe { webview.CapturePreview(COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG, &stream, &handler) }.is_err() {
        on_snapshot(None);
    }
}

fn read_all(stream: &IStream) -> Option<Vec<u8>> {
    // SAFETY: lectura de un flujo en memoria propio, con el tamaño que él mismo da.
    unsafe {
        let mut stat = STATSTG::default();
        stream.Stat(&mut stat, STATFLAG_NONAME).ok()?;
        let len = usize::try_from(stat.cbSize).ok()?;
        stream.Seek(0, STREAM_SEEK_SET, None).ok()?;
        let mut data = vec![0u8; len];
        let mut read = 0u32;
        stream.Read(data.as_mut_ptr().cast(), len as u32, Some(&mut read)).ok().ok()?;
        data.truncate(read as usize);
        Some(data)
    }
}

#[cfg(test)]
mod tests {
    use super::WebPage;
    use std::time::{Duration, Instant};

    /// Ancho y alto de un PNG (cabecera IHDR).
    fn png_size(png: &[u8]) -> Option<(u32, u32)> {
        (png.starts_with(b"\x89PNG\r\n\x1a\n") && png.len() > 24).then(|| {
            (u32::from_be_bytes(png[16..20].try_into().unwrap()), u32::from_be_bytes(png[20..24].try_into().unwrap()))
        })
    }

    #[test]
    #[ignore = "abre WebView2 de verdad"]
    fn a_page_gives_png_snapshots_of_the_requested_size() {
        let dir = std::env::temp_dir().join("midulive-webview-test");
        let (tx, rx) = std::sync::mpsc::channel();
        let page = WebPage::open((320, 180), &dir, None, move |png| {
            let _ = tx.send(png);
        })
        .expect("hilo de la página");
        page.load("data:text/html,<body style='background:red'>hola</body>");
        let start = Instant::now();
        let mut size = None;
        while size.is_none() && start.elapsed() < Duration::from_secs(20) {
            page.snapshot();
            if let Ok(Some(png)) = rx.recv_timeout(Duration::from_secs(2)) {
                size = png_size(&png);
            }
        }
        assert_eq!(size, Some((320, 180)), "terminated: {}", page.terminated_flag().load(std::sync::atomic::Ordering::Relaxed));
    }
}

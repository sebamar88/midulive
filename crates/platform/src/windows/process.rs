//! Información y ajustes del proceso: CPU, memoria y hilos.

use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, GetProcessTimes, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
    THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_NORMAL,
};

/// Ejecuta `work` en un hilo propio llamado `name`. Un pánico no tumba el proceso:
/// el hook de pánicos ya lo ha registrado en disco.
pub fn spawn_detached(name: &str, work: impl FnOnce() + Send + 'static) {
    let clean: String = name.chars().filter(|&c| c != '\0').collect();
    let work = std::sync::Arc::new(std::sync::Mutex::new(Some(work)));
    let inner = work.clone();
    let spawned = std::thread::Builder::new().name(clean).spawn(move || {
        let work = inner.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(work) = work {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
        }
    });
    if let Err(e) = spawned {
        log::error!("No se pudo crear el hilo {name}: {e}; se ejecuta en el hilo actual");
        let work = work.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(work) = work {
            work();
        }
    }
}

fn seconds(t: FILETIME) -> f64 {
    // FILETIME cuenta intervalos de 100 ns.
    ((u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)) as f64 / 1e7
}

/// Segundos de CPU (usuario + sistema) que lleva consumidos el proceso.
pub fn cpu_time_secs() -> f64 {
    let (mut created, mut exited, mut kernel, mut user) =
        (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    // SAFETY: los cuatro punteros apuntan a variables locales válidas y `GetCurrentProcess`
    // devuelve un pseudo-manejador que no hay que cerrar.
    let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) };
    if ok.is_err() {
        return 0.0;
    }
    seconds(kernel) + seconds(user)
}

/// Prioridad pedida para un hilo (equivale a las clases de calidad de servicio de macOS).
#[derive(Clone, Copy, Debug)]
pub enum ThreadQos {
    UserInteractive,
    UserInitiated,
    Utility,
}

/// Fija la prioridad del hilo actual. `true` si el sistema la aceptó.
pub fn set_thread_qos(qos: ThreadQos) -> bool {
    let priority = match qos {
        ThreadQos::UserInteractive => THREAD_PRIORITY_ABOVE_NORMAL,
        ThreadQos::UserInitiated => THREAD_PRIORITY_NORMAL,
        ThreadQos::Utility => THREAD_PRIORITY_BELOW_NORMAL,
    };
    // SAFETY: `GetCurrentThread` devuelve un pseudo-manejador válido para este hilo.
    unsafe { SetThreadPriority(GetCurrentThread(), priority) }.is_ok()
}

/// Memoria privada del proceso en bytes.
pub fn phys_footprint() -> Option<u64> {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    // SAFETY: `counters` es una estructura local del tamaño que se declara; la API
    // acepta `PROCESS_MEMORY_COUNTERS_EX` como `PROCESS_MEMORY_COUNTERS` más larga.
    unsafe {
        GetProcessMemoryInfo(GetCurrentProcess(), (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast(), size)
    }
    .ok()?;
    Some(counters.PrivateUsage as u64)
}

/// En Windows no hay `sysctl`: siempre `None`.
pub fn sysctl_string(_name: &str) -> Option<String> {
    None
}

/// En Windows no hay `sysctl`: siempre `None`.
pub fn sysctl_u64(_name: &str) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phys_footprint_is_nonzero() {
        assert!(phys_footprint().is_some_and(|bytes| bytes > 0));
    }

    #[test]
    fn cpu_time_secs_is_monotonic() {
        let first = cpu_time_secs();
        let mut x = 0u64;
        for i in 0..5_000_000u64 {
            x = x.wrapping_add(i * i);
        }
        std::hint::black_box(x);
        assert!(cpu_time_secs() >= first);
    }

    #[test]
    fn spawn_detached_runs_work() {
        let (tx, rx) = std::sync::mpsc::channel();
        spawn_detached("test", move || tx.send(42).unwrap());
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(5)), Ok(42));
    }

    #[test]
    fn spawn_detached_survives_panics() {
        spawn_detached("panics", || panic!("esperado en el test"));
        let (tx, rx) = std::sync::mpsc::channel();
        spawn_detached("after", move || tx.send(1).unwrap());
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(5)), Ok(1));
    }
}

//! IOKit: uso de la GPU.

use crate::cf::string_keyed;
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType};
use std::ffi::{c_char, c_void};

type IoObject = u32;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingServices(main_port: u32, matching: *mut c_void, existing: *mut IoObject) -> i32;
    fn IOIteratorNext(iterator: IoObject) -> IoObject;
    fn IORegistryEntryCreateCFProperty(entry: IoObject, key: &CFString, allocator: *const c_void, options: u32)
    -> *mut CFType;
    fn IORegistryEntryGetRegistryEntryID(entry: IoObject, id: *mut u64) -> i32;
    fn IOObjectRelease(object: IoObject) -> i32;
}

/// Objeto de IOKit que se suelta al salir de ámbito.
struct Object(IoObject);

impl Drop for Object {
    fn drop(&mut self) {
        // SAFETY: objeto propio (devuelto con +1 por IOKit), que se suelta una vez.
        unsafe { IOObjectRelease(self.0) };
    }
}

/// «Device Utilization %» de las estadísticas del acelerador (IOAccelerator).
/// Con varias GPU se queda con la de `registry_id`; si no la encuentra, la más usada.
pub fn accelerator_utilization(registry_id: Option<u64>) -> Option<f32> {
    let key = CFString::from_static_str("PerformanceStatistics");
    let util_key = CFString::from_static_str("Device Utilization %");
    let mut matched = None;
    let mut highest: Option<f32> = None;
    // SAFETY: nombre de clase terminado en nulo.
    let matching = unsafe { IOServiceMatching(c"IOAccelerator".as_ptr()) };
    if matching.is_null() {
        return None;
    }
    let mut iter: IoObject = 0;
    // SAFETY: consume `matching` (siempre, también si falla) y rellena `iter`.
    if unsafe { IOServiceGetMatchingServices(0, matching, &mut iter) } != 0 || iter == 0 {
        return None;
    }
    let iter = Object(iter);
    loop {
        // SAFETY: iterador válido; devuelve cada entrada con +1 (0 al acabar).
        let entry = unsafe { IOIteratorNext(iter.0) };
        if entry == 0 {
            break;
        }
        let entry = Object(entry);
        // SAFETY: entrada y clave válidas; la propiedad se devuelve con +1 (o nula).
        let raw = unsafe { IORegistryEntryCreateCFProperty(entry.0, &key, std::ptr::null(), 0) };
        let util = std::ptr::NonNull::new(raw)
            // SAFETY: propiedad con +1 que pasa a CFRetained.
            .map(|p| unsafe { CFRetained::from_raw(p) })
            .and_then(|v| v.downcast::<CFDictionary>().ok())
            .and_then(|d| string_keyed(&d).get(&util_key)?.downcast::<CFNumber>().ok()?.as_i64())
            .map(|u| u.clamp(0, 100) as f32);
        if let Some(util) = util {
            let mut id = 0u64;
            if registry_id.is_some()
                // SAFETY: entrada válida y salida a una variable local.
                && unsafe { IORegistryEntryGetRegistryEntryID(entry.0, &mut id) } == 0
                && Some(id) == registry_id
            {
                matched = Some(util);
            }
            highest = Some(highest.map_or(util, |h| h.max(util)));
        }
    }
    matched.or(highest)
}

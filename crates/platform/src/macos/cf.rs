//! Utilidades de CoreFoundation.

use objc2_core_foundation::{CFBoolean, CFDictionary, CFMutableDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_foundation::{NSDictionary, NSString};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;

/// Diccionario mutable de claves `CFString`.
pub type Dict = CFRetained<CFMutableDictionary<CFString, CFType>>;

pub fn dict() -> Dict {
    CFMutableDictionary::<CFString, CFType>::empty()
}

pub fn set_i32(d: &Dict, key: &CFString, value: i32) {
    d.set(key, &CFNumber::new_i32(value));
}

pub fn set_bool(d: &Dict, key: &CFString, value: bool) {
    d.set(key, CFBoolean::new(value));
}

/// El diccionario como `CFDictionary` sin tipar (lo que piden las APIs C).
pub fn as_cfdict(d: &Dict) -> &CFDictionary {
    let opaque: &CFMutableDictionary = (**d).as_ref();
    opaque
}

/// `NSDictionary` de pares clave-valor.
pub fn nsdict(pairs: &[(&NSString, &AnyObject)]) -> Retained<NSDictionary<NSString, AnyObject>> {
    let Some(&(k0, v0)) = pairs.first() else {
        return NSDictionary::new();
    };
    if pairs.len() <= 8 {
        let mut keys = [k0; 8];
        let mut values = [v0; 8];
        for (i, &(k, v)) in pairs.iter().enumerate() {
            keys[i] = k;
            values[i] = v;
        }
        return NSDictionary::from_slices(&keys[..pairs.len()], &values[..pairs.len()]);
    }
    let keys: Vec<&NSString> = pairs.iter().map(|(k, _)| *k).collect();
    let values: Vec<&AnyObject> = pairs.iter().map(|(_, v)| *v).collect();
    NSDictionary::from_slices(&keys, &values)
}

/// Un `CFString` como `NSString` (tipos puenteados sin coste).
pub(crate) fn ns(s: &CFString) -> &NSString {
    // SAFETY: CFString y NSString son toll-free bridged: el mismo objeto.
    unsafe { &*(s as *const CFString as *const NSString) }
}

/// Diccionario sin tipar como diccionario de claves `CFString`.
///
/// Sólo se usa con diccionarios cuyas claves son `CFString` por contrato de
/// la API que los devuelve; los valores siguen siendo `CFType` genéricos y
/// se comprueban con `downcast` al leerlos.
pub(crate) fn string_keyed(d: &CFDictionary) -> &CFDictionary<CFString, CFType> {
    // SAFETY: misma representación; el tipo genérico sólo condiciona `get`,
    // que compara claves con CFEqual (válido con cualquier CFType).
    unsafe { &*(d as *const CFDictionary as *const CFDictionary<CFString, CFType>) }
}

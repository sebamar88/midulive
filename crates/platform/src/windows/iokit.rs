//! Uso de la GPU. Windows no tiene un equivalente sencillo de IOKit: sin dato.

pub fn accelerator_utilization(_registry_id: Option<u64>) -> Option<f32> {
    None
}

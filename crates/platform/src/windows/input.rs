//! Botones extra del ratón. En Windows todavía no hay gancho global: las asignaciones
//! se aceptan y nunca se dispara ninguna.

use std::sync::atomic::{AtomicBool, Ordering};

/// Primer botón que se puede asignar (la rueda). Los anteriores son los principales.
pub const FIRST_EXTRA_BUTTON: i64 = 2;

pub struct MouseButtonHook {
    learning: AtomicBool,
}

impl MouseButtonHook {
    pub fn start(_on_press: impl Fn(i64) + Send + 'static) -> Self {
        Self { learning: AtomicBool::new(false) }
    }

    pub fn set_buttons(&self, _buttons: impl IntoIterator<Item = i64>) {}

    pub fn set_learning(&self, on: bool) {
        self.learning.store(on, Ordering::Relaxed);
    }
}

/// Windows no pide permiso para escuchar el ratón.
pub fn has_permission() -> bool {
    true
}

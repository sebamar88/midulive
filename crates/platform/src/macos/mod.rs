// SPDX-License-Identifier: GPL-3.0-only
// Copyright © 2026 Miguel Ángel Durán (midudev). Additional terms under
// section 7 of the license (attribution, trademarks): see NOTICE.md.
//! Backend de macOS: frameworks de Apple (VideoToolbox, Metal, ScreenCaptureKit…).

pub mod aac;
pub mod av;
pub mod capture;
pub mod cf;
pub mod cg;
pub mod ci;
pub mod cm;
pub mod consts;
pub mod cv;
pub mod input;
pub mod iokit;
pub mod metal;
pub mod process;
pub mod text;
pub mod vision;
pub mod vt;
pub mod web;

/// Ejecuta código de Rust llamado desde el sistema (callbacks, delegados,
/// bloques) dentro de un `autoreleasepool`. Un pánico no puede atravesar marcos
/// de C/Objective-C: si ocurre, el hook ya lo ha registrado en disco y se
/// devuelve el valor de reserva sin tumbar la emisión.
pub(crate) fn from_system_or<R>(default: R, f: impl FnOnce() -> R) -> R {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| objc2::rc::autoreleasepool(|_| f()))) {
        Ok(value) => value,
        Err(_) => default,
    }
}

pub(crate) fn from_system(f: impl FnOnce()) {
    from_system_or((), f);
}

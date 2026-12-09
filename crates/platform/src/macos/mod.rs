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

/// Idiomas preferidos del usuario, el primero el principal (por ejemplo `es-ES`).
pub fn preferred_languages() -> Vec<String> {
    objc2::rc::autoreleasepool(|_| {
        objc2_foundation::NSLocale::preferredLanguages().iter().map(|l| l.to_string()).collect()
    })
}

/// Presión térmica del sistema.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Thermal {
    Nominal,
    Fair,
    Serious,
    Critical,
}

/// Estado térmico y modo de bajo consumo del sistema.
pub fn power_state() -> (Thermal, bool) {
    use objc2_foundation::{NSProcessInfo, NSProcessInfoThermalState};
    objc2::rc::autoreleasepool(|_| {
        let info = NSProcessInfo::processInfo();
        let thermal = match info.thermalState() {
            NSProcessInfoThermalState::Fair => Thermal::Fair,
            NSProcessInfoThermalState::Serious => Thermal::Serious,
            NSProcessInfoThermalState::Critical => Thermal::Critical,
            _ => Thermal::Nominal,
        };
        (thermal, info.isLowPowerModeEnabled())
    })
}

/// Versión del sistema tal como la da el SO y el nombre de su versión («Sonoma»…).
pub fn os_description() -> (String, &'static str) {
    objc2::rc::autoreleasepool(|_| {
        let info = objc2_foundation::NSProcessInfo::processInfo();
        let version = info.operatingSystemVersion();
        let release = match version.majorVersion {
            14 => "Sonoma",
            15 => "Sequoia",
            26 => "Tahoe",
            _ => "unknown",
        };
        (info.operatingSystemVersionString().to_string(), release)
    })
}

// SPDX-License-Identifier: GPL-3.0-only
// Copyright © 2026 Miguel Ángel Durán (midudev). Additional terms under
// section 7 of the license (attribution, trademarks): see NOTICE.md.
//! Backend de Windows (Win32, Media Foundation, D3D11). Solo lo que el motor
//! necesita para arrancar; el resto se añade módulo a módulo.

pub mod cg;
pub mod input;
pub mod iokit;
pub mod process;
pub mod system;

pub use system::{Thermal, power_state, preferred_languages};

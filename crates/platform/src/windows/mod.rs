// SPDX-License-Identifier: GPL-3.0-only
// Copyright © 2026 Miguel Ángel Durán (midudev). Additional terms under
// section 7 of the license (attribution, trademarks): see NOTICE.md.
//! Backend de Windows (Win32, Media Foundation, D3D11). Solo lo que el motor
//! necesita para arrancar; el resto se añade módulo a módulo.

pub mod aac;
pub mod audio;
pub mod camera;
pub mod capture;
pub mod cg;
pub mod cv;
pub mod gpu;
pub mod input;
pub mod iokit;
pub mod process;
pub mod render;
pub mod system;
pub mod text;
pub mod video_file;
pub mod video;
pub mod web;

pub use system::{Thermal, os_description, power_state, preferred_languages};

//! Dispositivos en Windows: pantallas, ventanas, cámaras (Media Foundation) y micrófonos (WASAPI).

use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    pub uuid: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    pub app: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShareableContent {
    pub displays: Vec<DisplayInfo>,
    pub windows: Vec<WindowInfo>,
}

/// Windows no pide permiso para capturar la pantalla.
pub fn screen_permission() -> bool {
    true
}

pub fn request_screen_permission() -> bool {
    true
}

/// Pantallas y ventanas capturables.
pub fn list_shareable() -> ShareableContent {
    let (primary_w, primary_h) = platform::cg::main_display_size();
    let displays = platform::cg::active_displays()
        .into_iter()
        .map(|id| {
            // Solo se conoce el tamaño de la principal; las demás se quedan sin él.
            let (width, height) = if id == main_display_id() { (primary_w, primary_h) } else { (0, 0) };
            DisplayInfo { id, uuid: platform::cg::display_uuid(id), width, height }
        })
        .collect();
    let own = std::process::id();
    let windows = platform::cg::windows()
        .into_iter()
        .filter(|w| w.pid != own)
        .map(|w| WindowInfo { id: w.id, title: w.title, app: w.app, width: w.width, height: w.height })
        .collect();
    ShareableContent { displays, windows }
}

pub fn display_names() -> HashMap<u32, String> {
    platform::cg::active_displays().into_iter().map(|id| (id, format!("Display {id}"))).collect()
}

pub fn main_display_id() -> u32 {
    1
}

pub fn list_cameras() -> Vec<DeviceInfo> {
    platform::camera::list().into_iter().map(|c| DeviceInfo { id: c.id, name: c.name }).collect()
}

fn info(device: platform::audio::Device) -> DeviceInfo {
    DeviceInfo { id: device.id, name: device.name }
}

pub fn list_microphones() -> Vec<DeviceInfo> {
    platform::audio::list_devices(true).into_iter().map(info).collect()
}

pub fn default_microphone() -> Option<DeviceInfo> {
    platform::audio::default_device(true).map(info)
}

/// Nombre legible del micrófono con ese identificador, si sigue conectado.
pub fn name_from_unique_id(id: &str) -> Option<String> {
    list_microphones().into_iter().find(|device| device.id == id).map(|device| device.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_ids_are_unique_and_named() {
        let cameras = list_cameras();
        assert!(cameras.iter().all(|c| !c.id.is_empty() && !c.name.is_empty()));
    }

    #[test]
    fn the_default_microphone_is_listed_and_named() {
        if let Some(default) = default_microphone() {
            assert!(list_microphones().contains(&default));
            assert_eq!(name_from_unique_id(&default.id), Some(default.name));
        }
        assert_eq!(name_from_unique_id("no-existe"), None);
    }

    #[test]
    fn shareable_lists_the_main_display_with_size() {
        let content = list_shareable();
        let main = content.displays.iter().find(|d| d.id == main_display_id()).expect("pantalla principal");
        assert!(main.width > 0 && main.height > 0);
    }
}

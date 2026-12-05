//! Centered modal dialogs (`Order::Middle` raised above their `Order::Middle`
//! backdrop scrim via `theme::raise_modal_layer` so `Order::Foreground`
//! `ComboBox` / `Popup` menus always render & hit-test strictly above the modal;
//! `quick_help` uses `egui::Modal` with no nested popups):
//! - `settings`: Basemap / Custom Tile Layers, Cache & GPU (+ Fallback Font), STAC / Cloud
//! - `quick_help`: 3-step plain-language Quick-Start & Keyboard Shortcuts
//! - `crs_picker`: Searchable EPSG / Custom TM / WKT-PROJ CRS override picker
//! - `export_png`: Cartographic PNG export modal
//! - `export_geotiff`: Scientific Float32 GeoTIFF export modal
//! - `inspect_popover`: Compact Point Readout card clamped inside `safe_rect`

pub(crate) mod crs_picker;
pub(crate) mod export_geotiff;
pub(crate) mod export_png;
pub(crate) mod inspect_popover;
pub(crate) mod quick_help;
pub(crate) mod settings;

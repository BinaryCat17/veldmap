#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(target_arch = "wasm32")]
mod web;

#[cfg(not(target_arch = "wasm32"))]
pub use native::NativeHttpClient as PlatformHttpClient;
#[cfg(target_arch = "wasm32")]
pub use web::FetchHttpClient as PlatformHttpClient;

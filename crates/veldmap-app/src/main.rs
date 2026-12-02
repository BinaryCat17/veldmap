//! Native desktop binary entrypoint for VeldMap.

#![forbid(unsafe_code)]

use eframe::egui;
use eframe::egui_wgpu;
use tracing_subscriber::EnvFilter;
#[cfg(not(any(debug_assertions, feature = "dev-remote")))]
use veldmap_app::parse_cli_args;
#[cfg(any(debug_assertions, feature = "dev-remote"))]
use veldmap_app::parse_cli_args_with_dev_remote;
use veldmap_app::{CliOutcome, VeldmapApp, clamp_to_primary_backends};

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new(
            "info,veldmap=debug,veldmap_app=debug,veldmap_core=debug,veldmap_raster=debug,veldmap_net=debug,veldmap_storage=debug,wgpu_core=warn,wgpu_hal=warn",
        )
    });
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}

fn main() -> eframe::Result<()> {
    init_tracing();

    let offline_env = std::env::var("VELDMAP_OFFLINE").ok();
    #[cfg(any(debug_assertions, feature = "dev-remote"))]
    let startup_outcome = {
        let dev_remote_env = std::env::var("VELDMAP_DEV_REMOTE").ok();
        let dev_remote_file_env = std::env::var("VELDMAP_DEV_REMOTE_FILE").ok();
        parse_cli_args_with_dev_remote(
            std::env::args_os().skip(1),
            offline_env.as_deref(),
            dev_remote_env.as_deref(),
            dev_remote_file_env.as_deref(),
        )
    };
    #[cfg(not(any(debug_assertions, feature = "dev-remote")))]
    let startup_outcome = parse_cli_args(std::env::args_os().skip(1), offline_env.as_deref());

    let startup = match startup_outcome {
        CliOutcome::Run(opts) => opts,
        CliOutcome::ExitWithMessage(msg) => {
            println!("{msg}");
            return Ok(());
        }
    };

    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([640.0, 480.0]),
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };

    if let egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
        setup.instance_descriptor.backends =
            clamp_to_primary_backends(setup.instance_descriptor.backends);
        tracing::info!(
            backends = ?setup.instance_descriptor.backends,
            power_preference = ?setup.power_preference,
            offline_locked = startup.offline_locked,
            "Starting VeldMap"
        );
    }

    eframe::run_native(
        veldmap_core::APP_NAME,
        options,
        Box::new(move |cc| Ok(Box::new(VeldmapApp::new_with_startup_options(cc, startup)?))),
    )
}

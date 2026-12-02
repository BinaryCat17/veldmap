//! Companion CLI controller (`veldmap-ctl`) for driving a running VeldMap
//! desktop instance launched with `--dev-remote`.
//!
//! Enabled automatically in debug builds (`debug_assertions`) and optionally in
//! release builds via `--features dev-remote`.

#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    #[cfg(any(debug_assertions, feature = "dev-remote"))]
    {
        veldmap_app::dev_remote::client::run_process_cli()
    }
    #[cfg(not(any(debug_assertions, feature = "dev-remote")))]
    {
        eprintln!("error: veldmap-ctl requires a debug build or --features dev-remote");
        std::process::ExitCode::from(2)
    }
}

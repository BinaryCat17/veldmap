# Building & Running VeldMap

## Prerequisites

- **Rust toolchain:** Rust `1.100` or newer (Rust 2024 edition). The repository pins the exact toolchain and components (`rustfmt`, `clippy`) in [rust-toolchain.toml](../rust-toolchain.toml).
- **C compiler (`cc`):** Required by self-contained bundled native crates (`libsqlite3-sys` for the SQLite tile cache, `ring` for TLS, and `zstd-sys` via the `zstd` crate in `veldmap-raster` and `veldmap-storage`—no external C system libraries or CMake required): `build-essential` on Debian/Ubuntu, Xcode Command Line Tools on macOS, or MSVC Build Tools on Windows.
- **Graphics driver:** A Vulkan, DirectX 12, or Metal driver (`wgpu::Backends::PRIMARY` minus `BROWSER_WEBGPU`). OpenGL/GLES and WebGPU are intentionally unsupported.
- **Linux system libraries:** X11/Wayland development headers are needed to compile `eframe`/`winit`:

```bash
sudo apt-get install -y \
  build-essential libxkbcommon-dev libwayland-dev libx11-dev \
  libxcursor-dev libxi-dev libxrandr-dev pkg-config
```

For headless GPU tests on Linux CI or machines without a hardware GPU, install `mesa-vulkan-drivers` (Lavapipe software Vulkan). Native OS file dialogs on Linux use `xdg-desktop-portal` over D-Bus (with `zenity` fallback); minimal window managers without a portal backend can still open files via drag-and-drop, `File ▾` / `Layers → + Add ▾ → Open URL or Path…`, or CLI path arguments.

## Build, Run & Verify

```bash
# Run the desktop application
cargo run -p veldmap-app

# Run formatting, lints (production + all targets), rustdoc, and full test suite (matching CI)
cargo fmt --all -- --check
cargo clippy --locked --workspace --lib --bins -- -D warnings
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps --all-features --document-private-items

# Require hardware/software GPU smoke tests to run instead of skipping (matches Linux/Windows CI)
VELDMAP_REQUIRE_GPU_TEST=1 cargo test --locked -p veldmap-app --test integration

# Verify headless non-UI crates in isolation
cargo test --locked -p veldmap-core --no-default-features
cargo test --locked -p veldmap-raster
cargo test --locked -p veldmap-storage
cargo test --locked -p veldmap-net

# Optional local hygiene checks (if installed)
cargo deny check
lychee --offline --no-progress docs/ assets/README.md README.md plan.md CONTRIBUTING.md SECURITY.md THIRD_PARTY_NOTICES.md
```

## Runtime Environment Variables

| Variable | Effect |
|---|---|
| `RUST_LOG` | Configures `tracing-subscriber` log filtering (default: `info,veldmap=debug,veldmap_app=debug,veldmap_core=debug,veldmap_raster=debug,veldmap_net=debug,veldmap_storage=debug,wgpu_core=warn,wgpu_hal=warn`). |
| `WGPU_BACKEND` | Selects `wgpu` backend(s): `primary`, `vulkan` (`vk`), `dx12` (`d3d12`), or `metal` (`mtl`). OpenGL/GLES/WebGPU values are ignored with a warning. |
| `WGPU_POWER_PREF` | Selects adapter power preference: `high` (default), `low`, or `none`. |
| `VELDMAP_OFFLINE` | Set to `1` / `true` / `yes` / `on` (or pass `--offline` on the CLI) to enforce air-gap Offline Mode (`NetContext` is never initialized; overrides persisted `settings.offline_mode`). |
| `VELDMAP_DEV_REMOTE` | Set to `1` / `true` / `yes` / `on` (or pass `--dev-remote[=<path>]` on the CLI) to enable the loopback dev remote-control bridge. Compiled automatically in debug builds (`cargo run`) and opt-in for release builds via `--features dev-remote`. |
| `VELDMAP_DEV_REMOTE_FILE` | Optional override path for the private `dev-remote.json` discovery file used by `veldmap` (when `--dev-remote` / `VELDMAP_DEV_REMOTE=1` is enabled) and `veldmap-ctl`. Defaults to `config_dir/dev-remote.json`. |
| `VELDMAP_REQUIRE_GPU_TEST` | Set to `1` in headless test runs to fail if no `Backends::PRIMARY` adapter is found. |
| `COPERNICUS_ACCESS_KEY` / `COPERNICUS_ACCESS_SECRET` | *Planned (Slice 4B-1):* optional CDSE S3 credentials (not yet read). |

## Dev Remote Control & Live Screenshots

Debug builds (`cargo run -p veldmap-app`) compile the loopback dev remote-control bridge automatically (release builds omit it unless built with `--features dev-remote`). The bridge remains **off at runtime** until explicitly enabled with `--dev-remote` or `VELDMAP_DEV_REMOTE=1`.

When active, VeldMap binds a loopback-only (`127.0.0.1:0`) newline-delimited JSON-RPC listener, writes a private per-session bearer token + port to `dev-remote.json` (`0600` on Unix), and displays a `[REMOTE]` badge in the status bar:

```bash
# Launch VeldMap with the dev remote-control bridge active (debug build)
cargo run -p veldmap-app -- --dev-remote

# Inspect live UI/camera/layer state from another terminal (or an AI agent)
cargo run -p veldmap-app --bin veldmap-ctl -- state

# Capture a full-window screenshot (egui UI + wgpu globe), optionally with a logical coordinate grid
cargo run -p veldmap-app --bin veldmap-ctl -- screenshot target/live-shot/ui.png --grid

# Drive synthetic UI input without moving the OS cursor or stealing focus
cargo run -p veldmap-app --bin veldmap-ctl -- click 120 42
cargo run -p veldmap-app --bin veldmap-ctl -- drag 640 450 840 450 --steps 12
cargo run -p veldmap-app --bin veldmap-ctl -- scroll 640 450 0 120
cargo run -p veldmap-app --bin veldmap-ctl -- type "Alps"
cargo run -p veldmap-app --bin veldmap-ctl -- key Enter
cargo run -p veldmap-app --bin veldmap-ctl -- camera --lat 45.8 --lon 6.8 --height-m 15000
cargo run -p veldmap-app --bin veldmap-ctl -- open path/to/scene.tif
cargo run -p veldmap-app --bin veldmap-ctl -- resize 900 700
cargo run -p veldmap-app --bin veldmap-ctl -- wait 5
```

Pass `--dev-remote=<path>` (and `--discovery <path>` on `veldmap-ctl`) to isolate concurrent sessions. Release builds omit all remote-control code unless compiled with `--release --features dev-remote`.

## Dev Build Ergonomics

Dev builds in [Cargo.toml](../Cargo.toml) enable `opt-level = 2` with `debug = 0` for external dependencies (`[profile.dev.package."*"]`) and `debug = 0` for build scripts/proc-macros (`[profile.dev.build-override]`), keeping interactive frame rates and raster/codec performance responsive while minimizing dependency compile and link overhead. Workspace crates use `debug = "line-tables-only"` in `[profile.dev]` for full `file:line` backtraces with smaller `.rlib`/`.pdb` artifacts (set `CARGO_PROFILE_DEV_DEBUG=2` when full debugger variable inspection is needed). On Windows MSVC, [.cargo/config.toml](../.cargo/config.toml) selects the toolchain-bundled `rust-lld` linker (`lld-link` flavor) for faster debug linking.

//! Loopback TCP client and CLI argument parser for `veldmap-ctl`.
//!
//! Connects strictly to `127.0.0.1:<port>` (never an arbitrary host) using the
//! private discovery JSON written by a running `veldmap --dev-remote` session.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use veldmap_storage::{StoragePaths, from_json_str, read_json_limited, to_json_string};

use super::protocol::{
    DiscoveryRecord, MAX_DISCOVERY_FILE_BYTES, MAX_RESPONSE_LINE_BYTES, PROTOCOL_VERSION,
    RemoteCommand, RemoteModifiers, RemoteMouseButton, RemoteRequest, RemoteResponse,
    RemoteScrollUnit,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(20);

/// Parsed `veldmap-ctl` CLI invocation.
#[derive(Clone, Debug, PartialEq)]
pub enum CtlCliOutcome {
    /// Print help/usage text and exit `0`.
    Help(String),
    /// Execute a single remote command against the discovered VeldMap session.
    Run {
        discovery_path: Option<PathBuf>,
        command: RemoteCommand,
    },
}

/// Resolve the discovery JSON path from `--discovery`, `VELDMAP_DEV_REMOTE_FILE`,
/// or the default platform `StoragePaths::dev_remote_discovery_path()`.
pub fn resolve_discovery_path(
    cli_override: Option<&Path>,
    env_override: Option<&str>,
) -> Result<PathBuf, String> {
    if let Some(path) = cli_override {
        return Ok(path.to_path_buf());
    }
    if let Some(raw) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(raw));
    }
    let paths = StoragePaths::system_default()
        .map_err(|err| format!("failed to locate platform config directory: {err}"))?;
    Ok(paths.dev_remote_discovery_path())
}

/// Read the private discovery file and send one authenticated [`RemoteCommand`]
/// to `127.0.0.1:<port>`, returning the decoded [`RemoteResponse`].
pub fn send_command_via_discovery(
    discovery_path: &Path,
    command: RemoteCommand,
) -> Result<RemoteResponse, String> {
    let record: DiscoveryRecord = read_json_limited(discovery_path, MAX_DISCOVERY_FILE_BYTES)
        .map_err(|err| {
            format!(
                "failed to read dev-remote discovery file '{}': {err} (is VeldMap running with --dev-remote?)",
                discovery_path.display()
            )
        })?;
    if record.protocol_version != PROTOCOL_VERSION {
        return Err(format!(
            "protocol version mismatch: server uses v{}, client expects v{PROTOCOL_VERSION}",
            record.protocol_version
        ));
    }
    send_command_to_loopback(record.port, &record.token, command)
}

/// Send one authenticated [`RemoteCommand`] directly to `127.0.0.1:<port>`.
pub fn send_command_to_loopback(
    port: u16,
    token: &str,
    command: RemoteCommand,
) -> Result<RemoteResponse, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|err| format!("failed to connect to VeldMap dev-remote at {addr}: {err}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(CLIENT_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CLIENT_IO_TIMEOUT));

    let request = RemoteRequest {
        token: token.to_owned(),
        command,
    };
    let mut wire = to_json_string(&request)
        .map_err(|err| format!("failed to serialize request JSON: {err}"))?;
    wire.push('\n');
    stream
        .write_all(wire.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|err| format!("failed to write request to {addr}: {err}"))?;

    let mut reader = BufReader::new(&stream);
    let mut buf = Vec::with_capacity(256);
    reader
        .by_ref()
        .take(MAX_RESPONSE_LINE_BYTES as u64 + 3)
        .read_until(b'\n', &mut buf)
        .map_err(|err| format!("failed to read response from {addr}: {err}"))?;
    if buf.is_empty() {
        return Err("connection closed by VeldMap without a response".to_owned());
    }
    if buf.ends_with(b"\n") {
        buf.pop();
        if buf.ends_with(b"\r") {
            buf.pop();
        }
    }
    if buf.len() > MAX_RESPONSE_LINE_BYTES {
        return Err(format!(
            "response exceeded {MAX_RESPONSE_LINE_BYTES}-byte limit"
        ));
    }
    let line =
        std::str::from_utf8(&buf).map_err(|_| "server response is not valid UTF-8".to_owned())?;
    from_json_str::<RemoteResponse>(line)
        .map_err(|err| format!("failed to parse server JSON response: {err}"))
}

fn absolutize_against(path: PathBuf, cwd: Option<&Path>) -> PathBuf {
    if path.is_absolute() {
        path
    } else if let Some(base) = cwd {
        base.join(path)
    } else {
        path
    }
}

fn usage_text() -> String {
    "Usage: veldmap-ctl [--discovery <path>] <COMMAND> [ARGS...]\n\
     \n\
     Commands:\n\
       ping\n\
       state\n\
       screenshot [path.png] [--grid] [--grid-step <pt>]\n\
       move <x> <y>\n\
       click <x> <y> [--button left|right|middle] [--double] [--ctrl] [--shift] [--alt] [--cmd]\n\
       drag <x1> <y1> <x2> <y2> [--button left|right|middle] [--steps <n>] [--ctrl] [--shift] [--alt] [--cmd]\n\
       scroll <x> <y> <dx> <dy> [--unit point|line|page] [--ctrl] [--shift] [--alt] [--cmd]\n\
       key <name> [--ctrl] [--shift] [--alt] [--cmd]\n\
       type <text>\n\
       camera --lat <deg> --lon <deg> [--height-m <m> | --radius-deg <deg>] [--heading <deg>]\n\
       open <path>\n\
       resize <width> <height>\n\
       wait <frames>"
        .to_owned()
}

fn parse_f32_arg(raw: &str, name: &str) -> Result<f32, String> {
    let val = raw
        .parse::<f32>()
        .map_err(|_| format!("invalid {name} value '{raw}'"))?;
    if !val.is_finite() {
        return Err(format!("{name} must be finite (got '{raw}')"));
    }
    Ok(val)
}

fn parse_f64_arg(raw: &str, name: &str) -> Result<f64, String> {
    let val = raw
        .parse::<f64>()
        .map_err(|_| format!("invalid {name} value '{raw}'"))?;
    if !val.is_finite() {
        return Err(format!("{name} must be finite (got '{raw}')"));
    }
    Ok(val)
}

fn parse_u32_arg(raw: &str, name: &str) -> Result<u32, String> {
    raw.parse::<u32>()
        .map_err(|_| format!("invalid {name} value '{raw}'"))
}

fn parse_mouse_button(raw: &str) -> Result<RemoteMouseButton, String> {
    match raw.to_ascii_lowercase().as_str() {
        "left" | "primary" => Ok(RemoteMouseButton::Left),
        "right" | "secondary" => Ok(RemoteMouseButton::Right),
        "middle" => Ok(RemoteMouseButton::Middle),
        _ => Err(format!(
            "invalid mouse button '{raw}' (expected left|right|middle)"
        )),
    }
}

fn parse_scroll_unit(raw: &str) -> Result<RemoteScrollUnit, String> {
    match raw.to_ascii_lowercase().as_str() {
        "point" | "points" => Ok(RemoteScrollUnit::Point),
        "line" | "lines" => Ok(RemoteScrollUnit::Line),
        "page" | "pages" => Ok(RemoteScrollUnit::Page),
        _ => Err(format!(
            "invalid scroll unit '{raw}' (expected point|line|page)"
        )),
    }
}

fn parse_modifier_flag(flag: &str, mods: &mut RemoteModifiers) -> bool {
    match flag {
        "--ctrl" => {
            mods.ctrl = true;
            true
        }
        "--shift" => {
            mods.shift = true;
            true
        }
        "--alt" => {
            mods.alt = true;
            true
        }
        "--cmd" | "--command" => {
            mods.command = true;
            true
        }
        _ => false,
    }
}

fn optional_mods(mods: RemoteModifiers) -> Option<RemoteModifiers> {
    mods.any().then_some(mods)
}

/// Pure, hermetic parser for `veldmap-ctl` CLI arguments.
///
/// Relative paths passed to `screenshot` and `open` are resolved against `cwd`
/// so `veldmap-ctl` and a running `veldmap` process never disagree on working
/// directories.
pub fn parse_ctl_args(
    args: impl IntoIterator<Item = OsString>,
    cwd: Option<&Path>,
) -> Result<CtlCliOutcome, String> {
    let raw_args: Vec<String> = args
        .into_iter()
        .map(|s| {
            s.into_string()
                .map_err(|bad| format!("non-UTF-8 argument '{}'", bad.to_string_lossy()))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut idx = 0usize;
    let mut discovery_path: Option<PathBuf> = None;

    while idx < raw_args.len() {
        match raw_args[idx].as_str() {
            "-h" | "--help" => return Ok(CtlCliOutcome::Help(usage_text())),
            "--discovery" => {
                let Some(val) = raw_args.get(idx + 1) else {
                    return Err("--discovery requires a path argument".to_owned());
                };
                if val.trim().is_empty() {
                    return Err("--discovery path cannot be empty".to_owned());
                }
                discovery_path = Some(absolutize_against(PathBuf::from(val), cwd));
                idx += 2;
            }
            arg if arg.starts_with("--discovery=") => {
                let val = &arg["--discovery=".len()..];
                if val.trim().is_empty() {
                    return Err("--discovery= path cannot be empty".to_owned());
                }
                discovery_path = Some(absolutize_against(PathBuf::from(val), cwd));
                idx += 1;
            }
            _ => break,
        }
    }

    let Some(subcmd) = raw_args.get(idx).map(String::as_str) else {
        return Ok(CtlCliOutcome::Help(usage_text()));
    };
    let rest = &raw_args[idx + 1..];

    let command = match subcmd {
        "ping" => {
            if !rest.is_empty() {
                return Err("ping accepts no additional arguments".to_owned());
            }
            RemoteCommand::Ping
        }
        "state" => {
            if !rest.is_empty() {
                return Err("state accepts no additional arguments".to_owned());
            }
            RemoteCommand::State
        }
        "screenshot" => {
            let mut path: Option<PathBuf> = None;
            let mut grid = None;
            let mut grid_step = None;
            let mut positional_only = false;
            let mut i = 0;
            while i < rest.len() {
                if !positional_only {
                    match rest[i].as_str() {
                        "-h" | "--help" => return Ok(CtlCliOutcome::Help(usage_text())),
                        "--" => {
                            positional_only = true;
                            i += 1;
                            continue;
                        }
                        "--grid" => {
                            grid = Some(true);
                            i += 1;
                            continue;
                        }
                        "--grid-step" => {
                            let Some(val) = rest.get(i + 1) else {
                                return Err("--grid-step requires an integer value".to_owned());
                            };
                            grid_step = Some(parse_u32_arg(val, "grid-step")?);
                            grid = Some(true);
                            i += 2;
                            continue;
                        }
                        flag if flag.starts_with("--") => {
                            return Err(format!("unknown screenshot flag '{flag}'"));
                        }
                        _ => {}
                    }
                }
                let pos = rest[i].as_str();
                if path.is_some() {
                    return Err(format!("unexpected extra screenshot argument '{pos}'"));
                }
                path = Some(absolutize_against(PathBuf::from(pos), cwd));
                i += 1;
            }
            RemoteCommand::Screenshot {
                path,
                grid,
                grid_step,
            }
        }
        "move" => {
            if rest.len() != 2 {
                return Err("usage: move <x> <y>".to_owned());
            }
            RemoteCommand::Move {
                x: parse_f32_arg(&rest[0], "x")?,
                y: parse_f32_arg(&rest[1], "y")?,
            }
        }
        "click" => {
            if rest.len() < 2 {
                return Err(
                    "usage: click <x> <y> [--button left|right|middle] [--double] [--ctrl|--shift|--alt|--cmd]"
                        .to_owned(),
                );
            }
            let x = parse_f32_arg(&rest[0], "x")?;
            let y = parse_f32_arg(&rest[1], "y")?;
            let mut button = None;
            let mut double = None;
            let mut mods = RemoteModifiers::default();
            let mut i = 2;
            while i < rest.len() {
                let flag = rest[i].as_str();
                if parse_modifier_flag(flag, &mut mods) {
                    i += 1;
                } else if flag == "--double" {
                    double = Some(true);
                    i += 1;
                } else if flag == "--button" {
                    let Some(val) = rest.get(i + 1) else {
                        return Err("--button requires left|right|middle".to_owned());
                    };
                    button = Some(parse_mouse_button(val)?);
                    i += 2;
                } else {
                    return Err(format!("unknown click argument '{flag}'"));
                }
            }
            RemoteCommand::Click {
                x,
                y,
                button,
                double,
                modifiers: optional_mods(mods),
            }
        }
        "drag" => {
            if rest.len() < 4 {
                return Err(
                    "usage: drag <x1> <y1> <x2> <y2> [--button left|right|middle] [--steps <n>] [--ctrl|--shift|--alt|--cmd]"
                        .to_owned(),
                );
            }
            let from_x = parse_f32_arg(&rest[0], "x1")?;
            let from_y = parse_f32_arg(&rest[1], "y1")?;
            let to_x = parse_f32_arg(&rest[2], "x2")?;
            let to_y = parse_f32_arg(&rest[3], "y2")?;
            let mut button = None;
            let mut steps = None;
            let mut mods = RemoteModifiers::default();
            let mut i = 4;
            while i < rest.len() {
                let flag = rest[i].as_str();
                if parse_modifier_flag(flag, &mut mods) {
                    i += 1;
                } else if flag == "--button" {
                    let Some(val) = rest.get(i + 1) else {
                        return Err("--button requires left|right|middle".to_owned());
                    };
                    button = Some(parse_mouse_button(val)?);
                    i += 2;
                } else if flag == "--steps" {
                    let Some(val) = rest.get(i + 1) else {
                        return Err("--steps requires an integer value".to_owned());
                    };
                    steps = Some(parse_u32_arg(val, "steps")?);
                    i += 2;
                } else {
                    return Err(format!("unknown drag argument '{flag}'"));
                }
            }
            RemoteCommand::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                button,
                steps,
                modifiers: optional_mods(mods),
            }
        }
        "scroll" => {
            if rest.len() < 4 {
                return Err(
                    "usage: scroll <x> <y> <dx> <dy> [--unit point|line|page] [--ctrl|--shift|--alt|--cmd]"
                        .to_owned(),
                );
            }
            let x = parse_f32_arg(&rest[0], "x")?;
            let y = parse_f32_arg(&rest[1], "y")?;
            let dx = parse_f32_arg(&rest[2], "dx")?;
            let dy = parse_f32_arg(&rest[3], "dy")?;
            let mut unit = None;
            let mut mods = RemoteModifiers::default();
            let mut i = 4;
            while i < rest.len() {
                let flag = rest[i].as_str();
                if parse_modifier_flag(flag, &mut mods) {
                    i += 1;
                } else if flag == "--unit" {
                    let Some(val) = rest.get(i + 1) else {
                        return Err("--unit requires point|line|page".to_owned());
                    };
                    unit = Some(parse_scroll_unit(val)?);
                    i += 2;
                } else {
                    return Err(format!("unknown scroll argument '{flag}'"));
                }
            }
            RemoteCommand::Scroll {
                x,
                y,
                dx,
                dy,
                unit,
                modifiers: optional_mods(mods),
            }
        }
        "key" => {
            if rest.is_empty() {
                return Err("usage: key <name> [--ctrl|--shift|--alt|--cmd]".to_owned());
            }
            let key = rest[0].clone();
            let mut mods = RemoteModifiers::default();
            for flag in &rest[1..] {
                if !parse_modifier_flag(flag.as_str(), &mut mods) {
                    return Err(format!("unknown key argument '{flag}'"));
                }
            }
            RemoteCommand::Key {
                key,
                modifiers: optional_mods(mods),
            }
        }
        "type" => {
            if rest.len() != 1 {
                return Err("usage: type <text>".to_owned());
            }
            RemoteCommand::Type {
                text: rest[0].clone(),
            }
        }
        "camera" => {
            let mut lat = None;
            let mut lon = None;
            let mut height_m = None;
            let mut radius_deg = None;
            let mut heading_deg = None;
            let mut i = 0;
            while i < rest.len() {
                let flag = rest[i].as_str();
                if matches!(
                    flag,
                    "--lat" | "--lon" | "--height-m" | "--radius-deg" | "--heading"
                ) {
                    let Some(val) = rest.get(i + 1) else {
                        return Err(format!("{flag} requires a numeric value"));
                    };
                    match flag {
                        "--lat" => lat = Some(parse_f64_arg(val, "lat")?),
                        "--lon" => lon = Some(parse_f64_arg(val, "lon")?),
                        "--height-m" => height_m = Some(parse_f64_arg(val, "height-m")?),
                        "--radius-deg" => radius_deg = Some(parse_f64_arg(val, "radius-deg")?),
                        "--heading" => heading_deg = Some(parse_f64_arg(val, "heading")?),
                        _ => unreachable!(),
                    }
                    i += 2;
                } else {
                    return Err(format!("unknown camera flag '{flag}'"));
                }
            }
            let Some(lat) = lat else {
                return Err("camera requires --lat <deg>".to_owned());
            };
            let Some(lon) = lon else {
                return Err("camera requires --lon <deg>".to_owned());
            };
            RemoteCommand::SetCamera {
                lat,
                lon,
                height_m,
                radius_deg,
                heading_deg,
            }
        }
        "open" => {
            if rest.len() != 1 {
                return Err("usage: open <path>".to_owned());
            }
            RemoteCommand::OpenPath {
                path: absolutize_against(PathBuf::from(&rest[0]), cwd),
            }
        }
        "resize" => {
            if rest.len() != 2 {
                return Err("usage: resize <width> <height>".to_owned());
            }
            RemoteCommand::Resize {
                width: parse_f32_arg(&rest[0], "width")?,
                height: parse_f32_arg(&rest[1], "height")?,
            }
        }
        "wait" => {
            if rest.len() != 1 {
                return Err("usage: wait <frames>".to_owned());
            }
            RemoteCommand::WaitFrames {
                count: parse_u32_arg(&rest[0], "frames")?,
            }
        }
        other => return Err(format!("unknown command '{other}' (run with --help)")),
    };

    Ok(CtlCliOutcome::Run {
        discovery_path,
        command,
    })
}

/// Entry point invoked by the thin `veldmap-ctl` binary wrapper.
pub fn run_process_cli() -> std::process::ExitCode {
    let cwd = std::env::current_dir().ok();
    let parsed = match parse_ctl_args(std::env::args_os().skip(1), cwd.as_deref()) {
        Ok(outcome) => outcome,
        Err(err) => {
            eprintln!("error: {err}");
            return std::process::ExitCode::from(2);
        }
    };

    let (discovery_override, command) = match parsed {
        CtlCliOutcome::Help(text) => {
            println!("{text}");
            return std::process::ExitCode::SUCCESS;
        }
        CtlCliOutcome::Run {
            discovery_path,
            command,
        } => (discovery_path, command),
    };

    let env_file = std::env::var("VELDMAP_DEV_REMOTE_FILE").ok();
    let discovery_path =
        match resolve_discovery_path(discovery_override.as_deref(), env_file.as_deref()) {
            Ok(p) => p,
            Err(err) => {
                eprintln!("error: {err}");
                return std::process::ExitCode::from(1);
            }
        };

    match send_command_via_discovery(&discovery_path, command) {
        Ok(resp) => {
            match to_json_string(&resp) {
                Ok(line) => println!("{line}"),
                Err(err) => {
                    eprintln!("error: failed to format response JSON: {err}");
                    return std::process::ExitCode::from(1);
                }
            }
            if resp.ok {
                std::process::ExitCode::SUCCESS
            } else {
                std::process::ExitCode::from(1)
            }
        }
        Err(err) => {
            eprintln!("error: {err}");
            std::process::ExitCode::from(1)
        }
    }
}

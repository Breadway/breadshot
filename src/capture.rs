use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use crate::config::Config;

/// Sibling-app id in bread's `KNOWN_APPS` registry. Events publish as
/// `bread.shot.*`. See `EVENTS.md`.
pub(crate) const APP_ID: &str = "shot";

#[derive(Debug, Clone)]
pub enum Mode {
    /// Select a region interactively
    Region,
    /// Click to select a window
    Window,
    /// Click to select a monitor
    Output,
    /// Capture the active window
    ActiveWindow,
    /// Capture the active monitor
    ActiveOutput,
}

impl Mode {
    /// CLI / event-payload name (`region`, `active-window`, etc).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Region => "region",
            Self::Window => "window",
            Self::Output => "output",
            Self::ActiveWindow => "active-window",
            Self::ActiveOutput => "active-output",
        }
    }
}

pub struct Overrides {
    pub clipboard_only: bool,
    pub silent: bool,
    pub freeze: bool,
    pub annotate: bool,
    pub output_dir: Option<PathBuf>,
    pub filename: Option<String>,
}

/// What a successful capture left behind. `path` is `None` when the user
/// asked for clipboard-only, cancelled the annotator without saving, or
/// the save file was never written.
pub struct CaptureOutcome {
    pub clipboard: bool,
    pub path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Annotator {
    Satty,
    Swappy,
}

impl Annotator {
    fn name(self) -> &'static str {
        match self {
            Self::Satty => "satty",
            Self::Swappy => "swappy",
        }
    }
}

pub fn run(mode: &Mode, config: &Config, overrides: Overrides) -> Result<CaptureOutcome> {
    check_deps()?;

    let save_dir = overrides.output_dir.as_ref().unwrap_or(&config.save_dir);
    let filename = overrides.filename.unwrap_or_else(|| {
        format!(
            "{}_breadshot.png",
            chrono::Local::now().format(&config.date_format)
        )
    });
    let save_path = save_dir.join(&filename);

    let silent = overrides.silent || config.silent;
    let freeze = overrides.freeze || config.freeze;
    let clipboard_only = overrides.clipboard_only;
    let annotator = resolve_annotator(overrides.annotate || config.annotate);

    // Capture under the optional hyprpicker freeze, then drop it before
    // the annotator window appears so it can take the frozen frame.
    let captured_png = {
        let _freeze_guard = if freeze {
            FreezeGuard::try_spawn()
                .map_err(|e| tracing::warn!("freeze: {e}"))
                .ok()
        } else {
            None
        };

        let geometry = geometry_for_mode(mode)?;
        tracing::debug!("geometry: {geometry}");

        if annotator.is_some() {
            Some(grim_png(&geometry)?)
        } else if clipboard_only {
            copy_only(&geometry)?;
            None
        } else {
            std::fs::create_dir_all(save_dir)
                .with_context(|| format!("creating {}", save_dir.display()))?;
            save_and_copy(&geometry, &save_path)?;
            None
        }
    };

    if let (Some(tool), Some(png)) = (annotator, captured_png) {
        if !clipboard_only {
            std::fs::create_dir_all(save_dir)
                .with_context(|| format!("creating {}", save_dir.display()))?;
        }
        run_annotator(
            tool,
            &png,
            (!clipboard_only).then_some(save_path.as_path()),
            silent,
        )?;
    }

    // Both capture paths copy the PNG to the clipboard. `path` is null
    // when the user asked for clipboard-only (no file on disk) or the
    // annotator exited without writing the save file.
    let path = if clipboard_only || !save_path.exists() {
        None
    } else {
        Some(save_path.as_path())
    };

    emit_captured(mode, true, path);

    // The annotator owns its own copy/save notifications.
    if !silent && annotator.is_none() {
        let msg = if clipboard_only {
            "Copied to clipboard".to_string()
        } else {
            format!("Saved to <i>{}</i>", save_path.display())
        };
        send_notification("Screenshot", &msg, config.notif_timeout, &save_path);
    }

    Ok(CaptureOutcome {
        clipboard: true,
        path: path.map(Path::to_path_buf),
    })
}

// --- geometry ---

fn geometry_for_mode(mode: &Mode) -> Result<String> {
    match mode {
        Mode::Region => geometry_region(),
        Mode::Window => geometry_window().and_then(|g| trim_geometry(&g)),
        Mode::Output => geometry_output(),
        Mode::ActiveWindow => geometry_active_window().and_then(|g| trim_geometry(&g)),
        Mode::ActiveOutput => geometry_active_output(),
    }
}

fn geometry_region() -> Result<String> {
    slurp(&["-d"])
}

fn geometry_output() -> Result<String> {
    slurp(&["-or"])
}

fn geometry_window() -> Result<String> {
    let monitors = compositor_json("monitors")?;
    let clients = compositor_json("clients")?;
    slurp_piped(&["-r"], &visible_windows(&monitors, &clients).join("\n"))
}

/// Workspace ids can repeat on another monitor in Knead, so both have to match.
fn visible_windows(monitors: &Value, clients: &Value) -> Vec<String> {
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let shown: Vec<(Option<i64>, Option<i64>)> = list(monitors)
        .iter()
        .map(|m| (m["id"].as_i64(), m["activeWorkspace"]["id"].as_i64()))
        .collect();
    list(clients)
        .iter()
        .filter(|c| shown.contains(&(c["monitor"].as_i64(), c["workspace"]["id"].as_i64())))
        .map(|c| {
            format!(
                "{},{} {}x{}",
                c["at"][0].as_i64().unwrap_or(0),
                c["at"][1].as_i64().unwrap_or(0),
                c["size"][0].as_i64().unwrap_or(0),
                c["size"][1].as_i64().unwrap_or(0),
            )
        })
        .collect()
}

fn geometry_active_window() -> Result<String> {
    let w = compositor_json("activewindow")?;
    Ok(format!(
        "{},{} {}x{}",
        w["at"][0].as_i64().context("missing at[0]")?,
        w["at"][1].as_i64().context("missing at[1]")?,
        w["size"][0].as_i64().context("missing size[0]")?,
        w["size"][1].as_i64().context("missing size[1]")?,
    ))
}

fn geometry_active_output() -> Result<String> {
    let monitors = compositor_json("monitors")?;
    let focused = |m: &&Value| m["focused"].as_bool() == Some(true);
    let m = monitors
        .as_array()
        .and_then(|all| all.iter().find(focused))
        .context("no monitor is focused")?;

    monitor_geometry(m)
}

fn monitor_geometry(m: &Value) -> Result<String> {
    let x = m["x"].as_i64().unwrap_or(0);
    let y = m["y"].as_i64().unwrap_or(0);
    let w = m["width"].as_f64().context("missing width")?;
    let h = m["height"].as_f64().context("missing height")?;
    let scale = m["scale"].as_f64().unwrap_or(1.0);
    let turned = m["transform"].as_i64().unwrap_or(0) % 2 != 0;
    let (w, h) = if turned { (h, w) } else { (w, h) };
    Ok(format!(
        "{x},{y} {}x{}",
        (w / scale).round() as i64,
        (h / scale).round() as i64
    ))
}

// Clips window geometry to the logical bounds of the monitor layout.
// The compositor returns logical (scaled) coordinates, but a window
// can technically extend outside the visible area.
fn trim_geometry(geometry: &str) -> Result<String> {
    let (xy, wh) = geometry.split_once(' ').context("invalid geometry")?;
    let (xs, ys) = xy.split_once(',').context("invalid xy")?;
    let (ws, hs) = wh.split_once('x').context("invalid wh")?;
    let x: i64 = xs.trim().parse().context("invalid x")?;
    let y: i64 = ys.trim().parse().context("invalid y")?;
    let w: i64 = ws.trim().parse().context("invalid w")?;
    let h: i64 = hs.trim().parse().context("invalid h")?;

    let monitors = compositor_json("monitors")?;
    let monitors = monitors.as_array().context("monitors not an array")?;

    let (max_x, max_y, min_x, min_y) =
        monitors
            .iter()
            .fold((i64::MIN, i64::MIN, i64::MAX, i64::MAX), |acc, m| {
                let mx = m["x"].as_i64().unwrap_or(0);
                let my = m["y"].as_i64().unwrap_or(0);
                let mw = m["width"].as_f64().unwrap_or(0.0);
                let mh = m["height"].as_f64().unwrap_or(0.0);
                let scale = m["scale"].as_f64().unwrap_or(1.0);
                let transform = m["transform"].as_i64().unwrap_or(0);
                let (lw, lh) = if transform % 2 == 0 {
                    ((mw / scale).round() as i64, (mh / scale).round() as i64)
                } else {
                    ((mh / scale).round() as i64, (mw / scale).round() as i64)
                };
                (
                    acc.0.max(mx + lw),
                    acc.1.max(my + lh),
                    acc.2.min(mx),
                    acc.3.min(my),
                )
            });

    let mut cx = x;
    let mut cy = y;
    let mut cw = w;
    let mut ch = h;
    if x + w > max_x {
        cw = max_x - x;
    }
    if y + h > max_y {
        ch = max_y - y;
    }
    if x < min_x {
        cx = min_x;
        cw += x - min_x;
    }
    if y < min_y {
        cy = min_y;
        ch += y - min_y;
    }

    Ok(format!("{cx},{cy} {cw}x{ch}"))
}

// --- capture ---

fn grim_png(geometry: &str) -> Result<Vec<u8>> {
    let out = Command::new("grim")
        .args(["-g", geometry, "-"])
        .output()
        .context("running grim")?;
    if !out.status.success() {
        bail!("grim exited with {}", out.status);
    }
    Ok(out.stdout)
}

fn resolve_annotator(requested: bool) -> Option<Annotator> {
    if !requested {
        return None;
    }
    match find_annotator() {
        Some(tool) => Some(tool),
        None => {
            eprintln!("breadshot: satty or swappy not found; capturing without annotation");
            eprintln!(
                "install satty (preferred) or swappy to freeze the frame and annotate (arrows/text/rect)"
            );
            tracing::warn!("annotate requested but satty/swappy missing");
            None
        }
    }
}

fn find_annotator() -> Option<Annotator> {
    if in_path("satty") {
        Some(Annotator::Satty)
    } else if in_path("swappy") {
        Some(Annotator::Swappy)
    } else {
        None
    }
}

fn annotator_args(tool: Annotator, save_path: Option<&Path>, silent: bool) -> Vec<String> {
    match tool {
        Annotator::Satty => {
            let mut args = vec![
                "--filename".into(),
                "-".into(),
                "--fullscreen".into(),
                "--copy-command".into(),
                "wl-copy".into(),
            ];
            if let Some(path) = save_path {
                args.push("--output-filename".into());
                args.push(path.to_string_lossy().into_owned());
                args.push("--save-after-copy".into());
            }
            if silent {
                args.push("--disable-notifications".into());
            }
            // Last so a value-taking satty does not swallow the next flag.
            args.push("--early-exit".into());
            args
        }
        Annotator::Swappy => {
            let mut args = vec!["-f".into(), "-".into()];
            if let Some(path) = save_path {
                args.push("-o".into());
                args.push(path.to_string_lossy().into_owned());
            }
            args
        }
    }
}

fn run_annotator(
    tool: Annotator,
    png: &[u8],
    save_path: Option<&Path>,
    silent: bool,
) -> Result<()> {
    let mut child = Command::new(tool.name())
        .args(annotator_args(tool, save_path, silent))
        .stdin(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawning {}", tool.name()))?;

    child
        .stdin
        .take()
        .context("annotator stdin")?
        .write_all(png)
        .context("piping screenshot to annotator")?;

    let status = child.wait().context("waiting for annotator")?;
    if !status.success() {
        bail!("{} exited with {status}", tool.name());
    }
    Ok(())
}

fn copy_only(geometry: &str) -> Result<()> {
    let mut grim = Command::new("grim")
        .args(["-g", geometry, "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("spawning grim")?;

    let stdout = grim.stdout.take().context("grim stdout")?;

    let mut wl_copy = Command::new("wl-copy")
        .args(["--type", "image/png"])
        .stdin(stdout)
        .spawn()
        .context("spawning wl-copy")?;

    grim.wait().context("waiting for grim")?;
    wl_copy.wait().context("waiting for wl-copy")?;

    Ok(())
}

fn save_and_copy(geometry: &str, path: &Path) -> Result<()> {
    let status = Command::new("grim")
        .args(["-g", geometry, path.to_str().unwrap_or("")])
        .status()
        .context("running grim")?;

    if !status.success() {
        bail!("grim exited with {status}");
    }

    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;

    let mut wl_copy = Command::new("wl-copy")
        .args(["--type", "image/png"])
        .stdin(Stdio::piped())
        .spawn()
        .context("spawning wl-copy")?;

    wl_copy
        .stdin
        .take()
        .context("wl-copy stdin")?
        .write_all(&data)
        .context("piping to wl-copy")?;

    wl_copy.wait().context("waiting for wl-copy")?;

    Ok(())
}

/// Publishes `bread.shot.captured` into the bread event fabric. Fire-and-forget
/// and non-fatal by design (`BreadClient::emit` never blocks or errors this
/// caller): breadd being absent or not installed must never affect
/// breadshot's own capture path, only mean this one notification doesn't
/// go anywhere.
fn emit_captured(mode: &Mode, clipboard: bool, path: Option<&Path>) {
    bread_utils::bread_client::BreadClient::connect_without_bug_reporting(APP_ID).emit(
        "bread.shot.captured",
        captured_payload(mode, clipboard, path),
    );
}

fn captured_payload(mode: &Mode, clipboard: bool, path: Option<&Path>) -> serde_json::Value {
    serde_json::json!({
        "mode": mode.as_str(),
        "clipboard": clipboard,
        "path": path.map(|p| p.to_string_lossy().into_owned()),
    })
}

fn send_notification(title: &str, msg: &str, timeout: u32, path: &Path) {
    let mut cmd = Command::new("notify-send");
    cmd.args([title, msg, "-t", &timeout.to_string(), "-a", "breadshot"]);
    if path.exists() {
        cmd.args(["-i", path.to_str().unwrap_or("")]);
    }
    if let Err(e) = cmd.status() {
        tracing::warn!("notify-send: {e}");
    }
}

// --- helpers ---

/// Asks Hyprland or Knead, whichever is running.
fn compositor_json(query: &str) -> Result<Value> {
    bread_utils::hypr::request_json(&format!("j/{query}"))
        .with_context(|| format!("the compositor did not answer {query}"))
}

fn slurp(args: &[&str]) -> Result<String> {
    let out = Command::new("slurp")
        .args(args)
        .output()
        .context("running slurp")?;
    if !out.status.success() {
        bail!("selection cancelled");
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn slurp_piped(args: &[&str], stdin_data: &str) -> Result<String> {
    let mut child = Command::new("slurp")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("spawning slurp")?;

    child
        .stdin
        .take()
        .context("slurp stdin")?
        .write_all(stdin_data.as_bytes())
        .context("writing to slurp")?;

    let out = child.wait_with_output().context("waiting for slurp")?;
    if !out.status.success() {
        bail!("selection cancelled");
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn in_path(cmd: &str) -> bool {
    std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).any(|dir| dir.join(cmd).exists()))
        .unwrap_or(false)
}

fn check_deps() -> Result<()> {
    let required = ["grim", "slurp", "wl-copy"];
    let missing: Vec<_> = required.iter().copied().filter(|&d| !in_path(d)).collect();
    if !missing.is_empty() {
        bail!("missing required tools: {}", missing.join(", "));
    }
    Ok(())
}

// --- freeze ---

struct FreezeGuard {
    child: std::process::Child,
}

impl FreezeGuard {
    fn try_spawn() -> Result<Self> {
        if !in_path("hyprpicker") {
            bail!("hyprpicker not installed");
        }
        let child = Command::new("hyprpicker")
            .args(["-r", "-z"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("spawning hyprpicker")?;
        std::thread::sleep(Duration::from_millis(200));
        Ok(Self { child })
    }
}

impl Drop for FreezeGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_as_str_matches_cli_names() {
        assert_eq!(Mode::Region.as_str(), "region");
        assert_eq!(Mode::Window.as_str(), "window");
        assert_eq!(Mode::Output.as_str(), "output");
        assert_eq!(Mode::ActiveWindow.as_str(), "active-window");
        assert_eq!(Mode::ActiveOutput.as_str(), "active-output");
    }

    #[test]
    fn captured_payload_clipboard_only_has_null_path() {
        let v = captured_payload(&Mode::Region, true, None);
        assert_eq!(v["mode"], "region");
        assert_eq!(v["clipboard"], true);
        assert!(v["path"].is_null());
    }

    #[test]
    fn captured_payload_saved_file_includes_path() {
        let path = Path::new("/tmp/shot.png");
        let v = captured_payload(&Mode::ActiveOutput, true, Some(path));
        assert_eq!(v["mode"], "active-output");
        assert_eq!(v["clipboard"], true);
        assert_eq!(v["path"], "/tmp/shot.png");
    }

    #[test]
    fn satty_args_fullscreen_copy_and_early_exit() {
        let args = annotator_args(Annotator::Satty, None, false);
        assert_eq!(
            args,
            [
                "--filename",
                "-",
                "--fullscreen",
                "--copy-command",
                "wl-copy",
                "--early-exit"
            ]
        );
    }

    #[test]
    fn satty_args_save_path_and_silent() {
        let path = Path::new("/tmp/shot.png");
        let args = annotator_args(Annotator::Satty, Some(path), true);
        assert_eq!(
            args,
            [
                "--filename",
                "-",
                "--fullscreen",
                "--copy-command",
                "wl-copy",
                "--output-filename",
                "/tmp/shot.png",
                "--save-after-copy",
                "--disable-notifications",
                "--early-exit"
            ]
        );
    }

    #[test]
    fn swappy_args_stdin_and_optional_output() {
        assert_eq!(annotator_args(Annotator::Swappy, None, true), ["-f", "-"]);
        let path = Path::new("/tmp/shot.png");
        assert_eq!(
            annotator_args(Annotator::Swappy, Some(path), false),
            ["-f", "-", "-o", "/tmp/shot.png"]
        );
    }

    #[test]
    fn annotator_prefers_satty_name() {
        assert_eq!(Annotator::Satty.name(), "satty");
        assert_eq!(Annotator::Swappy.name(), "swappy");
    }
}

//! sway-slide: animated workspace switching for plain sway.
//!
//! sway cannot animate workspaces, but it can capture single windows, hidden
//! ones included. The daemon captures the windows of the old and the new
//! workspace, lays them out on an overlay above the real (instantly switched)
//! workspace, and slides them. Every window is a subsurface, so sway's own GPU
//! renderer does the drawing and a frame costs next to nothing here.
mod gbm;
mod ipc;
mod kitty;
mod wl;

use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::Duration;

const USAGE: &str = "usage: sway-slide next | prev | N | take N
       sway-slide daemon WALLPAPER [SPEED]   (SPEED: default 30, higher is faster)";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Next,
    Prev,
    Go(i64),
    /// Move the focused window to the workspace and follow it.
    Take(i64),
}

impl Action {
    fn parse(words: &[&str]) -> Option<Self> {
        match words {
            ["next"] => Some(Action::Next),
            ["prev"] => Some(Action::Prev),
            ["take", n] => n.parse().ok().map(Action::Take),
            [n] => n.parse().ok().map(Action::Go),
            _ => None,
        }
    }

    /// The plain sway command with the same result, minus the animation.
    pub fn command(self) -> String {
        match self {
            Action::Next => "workspace next_on_output".into(),
            Action::Prev => "workspace prev_on_output".into(),
            Action::Go(n) => format!("workspace number {n}"),
            Action::Take(n) => format!("move container to workspace number {n}, workspace number {n}"),
        }
    }
}

fn socket_path() -> PathBuf {
    let var = |k| std::env::var(k).unwrap_or_default();
    PathBuf::from(var("XDG_RUNTIME_DIR")).join(format!("sway-slide.{}.sock", var("WAYLAND_DISPLAY")))
}

/// Reads one request; anything slow or malformed is dropped.
pub fn read_request(mut s: UnixStream) -> Option<Action> {
    s.set_read_timeout(Some(Duration::from_millis(50))).ok()?;
    let mut buf = [0u8; 64];
    let n = s.read(&mut buf).ok()?;
    let text = std::str::from_utf8(&buf[..n]).ok()?;
    Action::parse(&text.split_whitespace().collect::<Vec<_>>())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = args.iter().map(String::as_str).collect();

    if let ["daemon", wallpaper, rest @ ..] = words.as_slice() {
        let speed = rest.first().and_then(|s| s.parse().ok()).unwrap_or(30.0f64).clamp(5.0, 200.0);
        let path = socket_path();
        let _ = std::fs::remove_file(&path);
        let result = UnixListener::bind(&path)
            .map_err(Into::into)
            .and_then(|l| wl::daemon(l, wallpaper, speed));
        if let Err(e) = result {
            eprintln!("sway-slide: {e}");
            std::process::exit(1);
        }
        return;
    }

    let Some(action) = Action::parse(&words) else {
        eprintln!("{USAGE}");
        std::process::exit(2);
    };
    let sent = UnixStream::connect(socket_path()).and_then(|mut s| s.write_all(words.join(" ").as_bytes()));
    // No daemon: switch without the animation rather than leave the key dead.
    if sent.is_err() {
        if let Err(e) = ipc::Ipc::connect().and_then(|mut i| i.run(&action.command())) {
            eprintln!("sway-slide: {e}");
            std::process::exit(1);
        }
    }
}

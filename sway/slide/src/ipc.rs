//! Minimal sway IPC client, plus turning sway's tree into a list of windows.
use serde_json::Value;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

pub const COMMAND: u32 = 0;
pub const OUTPUTS: u32 = 3;
pub const TREE: u32 = 4;
pub const CONFIG: u32 = 9;

pub struct Ipc(UnixStream);

impl Ipc {
    pub fn connect() -> io::Result<Self> {
        let path = std::env::var("SWAYSOCK").map_err(io::Error::other)?;
        let s = UnixStream::connect(path)?;
        s.set_read_timeout(Some(Duration::from_secs(2)))?;
        Ok(Ipc(s))
    }

    pub fn ask(&mut self, kind: u32, payload: &str) -> io::Result<Value> {
        let mut msg = b"i3-ipc".to_vec();
        msg.extend((payload.len() as u32).to_ne_bytes());
        msg.extend(kind.to_ne_bytes());
        msg.extend(payload.as_bytes());
        self.0.write_all(&msg)?;
        let mut head = [0u8; 14];
        self.0.read_exact(&mut head)?;
        let len = u32::from_ne_bytes(head[6..10].try_into().unwrap()) as usize;
        let mut body = vec![0; len];
        self.0.read_exact(&mut body)?;
        serde_json::from_slice(&body).map_err(io::Error::other)
    }

    pub fn run(&mut self, cmd: &str) -> io::Result<()> {
        self.ask(COMMAND, cmd).map(|_| ())
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

pub fn rect(v: &Value) -> Rect {
    let n = |k: &str| v[k].as_i64().unwrap_or(0) as i32;
    Rect { x: n("x"), y: n("y"), w: n("width"), h: n("height") }
}

/// Border colours (0xRRGGBB) taken from sway's config.
pub struct Colors {
    focused: u32,
    inactive: u32,
    unfocused: u32,
}

impl Colors {
    pub fn load(ipc: &mut Ipc) -> Self {
        let mut c = Colors { focused: 0x285577, inactive: 0x5f676a, unfocused: 0x222222 };
        let Ok(v) = ipc.ask(CONFIG, "") else { return c };
        let mut vars: HashMap<&str, &str> = HashMap::new();
        for line in v["config"].as_str().unwrap_or("").lines() {
            let w: Vec<&str> = line.split_whitespace().collect();
            if w.len() >= 3 && w[0] == "set" {
                vars.insert(w[1], w[2]);
            }
            let slot = match w.first() {
                Some(&"client.focused") => &mut c.focused,
                Some(&"client.focused_inactive") => &mut c.inactive,
                Some(&"client.unfocused") => &mut c.unfocused,
                _ => continue,
            };
            // border bg text [indicator [child_border]]; child_border defaults to bg
            if let Some(s) = w.get(5).or(w.get(2)) {
                let s = vars.get(s).unwrap_or(s).trim_start_matches('#');
                if let Some(n) = s.get(..6).and_then(|s| u32::from_str_radix(s, 16).ok()) {
                    *slot = n;
                }
            }
        }
        c
    }
}

#[derive(Debug)]
pub struct Win {
    pub id: i64,
    pub ident: String,
    pub pid: i64,
    /// Whole container and the client area inside it, relative to the output.
    pub outer: Rect,
    pub inner: Rect,
    pub title: Option<Rect>,
    pub color: u32,
    pub sticky: bool,
    pub fullscreen: bool,
}

pub struct Workspace<'a> {
    pub node: &'a Value,
    pub name: &'a str,
    pub num: i64,
}

pub struct Screen<'a> {
    pub output: &'a Value,
    pub workspaces: Vec<Workspace<'a>>,
    pub current: usize,
}

fn kids<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v[key].as_array().map_or(&[], |a| a)
}

fn focused_child(v: &Value) -> Option<&Value> {
    let id = kids(v, "focus").first()?;
    kids(v, "nodes").iter().chain(kids(v, "floating_nodes")).find(|c| c["id"] == *id)
}

pub fn focused_leaf(v: &Value) -> i64 {
    let mut v = v;
    while let Some(c) = focused_child(v) {
        v = c;
    }
    v["id"].as_i64().unwrap_or(-1)
}

/// The output that has focus, with its workspaces in sway's order.
pub fn focused_screen(tree: &Value) -> Option<Screen<'_>> {
    let output = focused_child(tree)?;
    let current = focused_child(output)?;
    let workspaces: Vec<_> = kids(output, "nodes")
        .iter()
        .filter(|n| n["type"] == "workspace")
        .map(|node| Workspace {
            node,
            name: node["name"].as_str().unwrap_or(""),
            num: node["num"].as_i64().unwrap_or(-1),
        })
        .collect();
    let current = workspaces.iter().position(|w| w.node["id"] == current["id"])?;
    Some(Screen { output, workspaces, current })
}

/// Is there a workspace with this number on some output other than `output`?
pub fn elsewhere(tree: &Value, output: &Value, num: i64) -> bool {
    kids(tree, "nodes")
        .iter()
        .filter(|o| o["id"] != output["id"])
        .any(|o| kids(o, "nodes").iter().any(|w| w["num"].as_i64() == Some(num)))
}

/// Windows of a workspace that would be on screen, bottom to top.
pub fn windows(ws: &Value, out: Rect, colors: &Colors) -> Vec<Win> {
    let mut w = Walk { out, colors, focused: focused_leaf(ws), wins: vec![] };
    if let Some(full) = find_fullscreen(ws) {
        w.walk(full, ws, true);
    } else {
        for c in kids(ws, "nodes").iter().chain(kids(ws, "floating_nodes")) {
            if shown(c, ws) {
                w.walk(c, ws, false);
            }
        }
    }
    w.wins
}

fn find_fullscreen(v: &Value) -> Option<&Value> {
    kids(v, "nodes").iter().chain(kids(v, "floating_nodes")).find_map(|c| {
        if c["fullscreen_mode"].as_i64().unwrap_or(0) != 0 { Some(c) } else { find_fullscreen(c) }
    })
}

/// Tabbed and stacked containers only show their focused tiling child.
fn shown(c: &Value, parent: &Value) -> bool {
    if c["type"] == "floating_con" || !matches!(parent["layout"].as_str(), Some("tabbed" | "stacked")) {
        return true;
    }
    let tiled = kids(parent, "nodes");
    let top = kids(parent, "focus").iter().find(|id| tiled.iter().any(|t| t["id"] == **id));
    top == Some(&c["id"])
}

struct Walk<'a> {
    out: Rect,
    colors: &'a Colors,
    focused: i64,
    wins: Vec<Win>,
}

impl Walk<'_> {
    fn walk(&mut self, v: &Value, parent: &Value, fullscreen: bool) {
        if !kids(v, "nodes").is_empty() {
            for c in kids(v, "nodes").iter().filter(|c| shown(c, v)) {
                self.walk(c, v, fullscreen);
            }
            return;
        }
        let Some(ident) = v["foreign_toplevel_identifier"].as_str() else { return };
        let id = v["id"].as_i64().unwrap_or(-1);
        let mut outer = rect(&v["rect"]);
        outer.x -= self.out.x;
        outer.y -= self.out.y;
        let mut inner = rect(&v["window_rect"]);
        inner.x += outer.x;
        inner.y += outer.y;
        let deco = rect(&v["deco_rect"]);
        let title = (!fullscreen && deco.h > 0).then(|| {
            let p = rect(&parent["rect"]);
            Rect { x: deco.x + p.x - self.out.x, y: deco.y + p.y - self.out.y, ..deco }
        });
        self.wins.push(Win {
            id,
            ident: ident.into(),
            pid: v["pid"].as_i64().unwrap_or(0),
            outer,
            inner,
            title,
            color: if id == self.focused {
                self.colors.focused
            } else if kids(parent, "focus").first() == Some(&v["id"]) {
                self.colors.inactive
            } else {
                self.colors.unfocused
            },
            sticky: v["sticky"] == true && v["type"] == "floating_con",
            fullscreen,
        });
    }
}

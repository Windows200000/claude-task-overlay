//! Shared overlay state (one card per project), the tool implementations,
//! persisted settings and the local control server.

use serde_json::{json, Map, Value};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Mutex, MutexGuard};

/// Control port; override with CLAUDE_OVERLAY_PORT (used for tests so they never touch a live overlay).
pub fn port() -> u16 {
    std::env::var("CLAUDE_OVERLAY_PORT").ok().and_then(|v| v.parse().ok()).unwrap_or(47615)
}
pub const DEFAULT_MARGIN: i32 = 5;
pub const DEFAULT_SNAP: i32 = 14;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pending,
    InProgress,
    Completed,
    /// Basically done, but the user needs to look at it ("i").
    Review,
}

#[derive(Clone)]
pub struct Item {
    pub content: String,
    pub status: Status,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HSnap {
    None,
    Left,
    Right,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum VSnap {
    None,
    Top,
    Bottom,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

/// Where the user put a card. Snapped axes follow the spacing setting.
#[derive(Clone, Copy)]
pub struct Placement {
    pub x: i32,
    pub y: i32,
    pub h: HSnap,
    pub v: VSnap,
}

/// A card dragged off screen shrinks to an arrow tab on `edge`, centred on `at`.
#[derive(Clone, Copy)]
pub struct Collapsed {
    pub edge: Edge,
    /// Centre of the tab along the edge, in screen pixels.
    pub at: i32,
    /// Screen coordinate of the edge itself (x for left/right, y for top/bottom).
    pub pos: i32,
}

/// This card is glued to another one (merged visually): directly below or above it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Rel {
    Below,
    Above,
    Left,
    Right,
}

#[derive(Clone)]
pub struct Attach {
    pub to: String,
    pub rel: Rel,
}

#[derive(Clone)]
pub struct Project {
    pub name: String,
    /// Quick short title shown in the card header (required with every new plan).
    pub title: String,
    pub intro: String,
    pub items: Vec<Item>,
    pub recap: Option<String>,
    pub ask: Option<String>,
    pub actions: Vec<String>,
    /// Parallel to `actions`: true = the buttons stay after a click, false = they disappear.
    pub keep: Vec<bool>,
    /// true = the buttons are a state selector (one stays highlighted, clicks switch it, they never disappear).
    pub state_mode: bool,
    pub selected: Option<String>,
    pub hidden: bool,
    /// false = removed from the tray list (kept in the background; any session using the project brings it back).
    pub listed: bool,
    /// Things the user did in the overlay (e.g. toggled a task) that Claude gets told with its next call.
    pub notes: Vec<String>,
    /// The user changed the list (toggle/reorder) since a session last updated it: the next full replacement is refused once.
    pub user_dirty: bool,
    /// Folded into another card's arrow (the leader): hidden until the leader's arrow is clicked.
    pub collapsed_with: Option<String>,
    pub placement: Option<Placement>,
    pub collapsed: Option<Collapsed>,
    pub attach: Option<Attach>,
    /// Label of the overlay button the user last clicked (handed to Claude with its next call).
    pub answer: Option<String>,
}

impl Project {
    fn new(name: &str) -> Project {
        Project {
            name: name.to_string(),
            title: String::new(),
            intro: String::new(),
            items: Vec::new(),
            recap: None,
            ask: None,
            actions: Vec::new(),
            keep: Vec::new(),
            state_mode: false,
            selected: None,
            hidden: false,
            listed: true,
            notes: Vec::new(),
            user_dirty: false,
            collapsed_with: None,
            placement: None,
            collapsed: None,
            attach: None,
            answer: None,
        }
    }

    pub fn has_content(&self) -> bool {
        !self.items.is_empty() || self.recap.is_some() || !self.intro.is_empty()
    }

    pub fn shown(&self) -> bool {
        if self.collapsed_with.is_some() {
            return false;
        }
        !self.hidden && self.listed && self.has_content()
    }

    fn clear_content(&mut self) {
        self.intro.clear();
        self.items.clear();
        self.recap = None;
        self.ask = None;
        self.actions.clear();
        self.keep.clear();
        self.state_mode = false;
        self.selected = None;
    }
}

#[derive(Clone)]
pub struct State {
    pub projects: Vec<Project>,
    pub click_through: bool,
    /// Gap to screen edges in logical (96 dpi) pixels.
    pub margin: i32,
    /// How close (logical px) a dragged card must get before it snaps to an edge or another card.
    pub snap: i32,
    pub corner: Corner,
    /// Dragging a card also carries the cards glued to its right (false = to its left).
    pub carry_right: bool,
}

impl State {
    const fn new() -> Self {
        State { projects: Vec::new(), click_through: false, margin: DEFAULT_MARGIN, snap: DEFAULT_SNAP, corner: Corner::TopRight, carry_right: false }
    }

    pub fn project_mut(&mut self, name: &str) -> &mut Project {
        if let Some(i) = self.projects.iter().position(|p| p.name == name) {
            return &mut self.projects[i];
        }
        self.projects.push(Project::new(name));
        self.projects.last_mut().unwrap()
    }
}

static STATE: Mutex<State> = Mutex::new(State::new());

pub fn lock() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn snapshot() -> State {
    lock().clone()
}

/// Closes a project's card and closes the gap it leaves: the card glued to it takes over its
/// slot (and its attachment), and the other cards glued to it stay glued to that card.
pub fn close_project(st: &mut State, name: &str, set_hidden: bool) {
    let (parent, placement) = match st.projects.iter().find(|p| p.name == name) {
        Some(p) => (p.attach.clone(), p.placement),
        None => return,
    };
    let children: Vec<(String, Rel)> = st
        .projects
        .iter()
        .filter(|p| p.shown() && p.name != name)
        .filter_map(|p| p.attach.as_ref().filter(|a| a.to == name).map(|a| (p.name.clone(), a.rel)))
        .collect();
    let successor = [Rel::Below, Rel::Right, Rel::Left, Rel::Above]
        .iter()
        .find_map(|r| children.iter().find(|(_, cr)| cr == r).map(|(n, _)| n.clone()));
    if let Some(succ) = successor {
        for (c, rel) in &children {
            if *c != succ {
                st.project_mut(c).attach = Some(Attach { to: succ.clone(), rel: *rel });
            }
        }
        let s = st.project_mut(&succ);
        match parent {
            Some(a) => s.attach = Some(a),
            None => {
                s.attach = None;
                s.placement = placement;
            }
        }
    }
    let p = st.project_mut(name);
    if set_hidden {
        p.hidden = true;
    }
    p.attach = None;
    p.placement = None;
    p.collapsed = None;
    p.collapsed_with = None;
}

fn parse_status(s: &str) -> Option<Status> {
    match s {
        "pending" => Some(Status::Pending),
        "in_progress" => Some(Status::InProgress),
        "completed" => Some(Status::Completed),
        "review" => Some(Status::Review),
        _ => None,
    }
}

fn project_name(args: &Value) -> String {
    let n = args.get("project").and_then(Value::as_str).unwrap_or("").trim();
    if n.is_empty() {
        "default".into()
    } else {
        n.chars().take(40).collect()
    }
}

fn describe(p: &Project) -> String {
    let n = p.items.len();
    if n == 0 {
        return "Plan is empty.".into();
    }
    if p.items.iter().all(|i| matches!(i.status, Status::Completed | Status::Review)) {
        return format!("Plan updated: all {n} steps completed.");
    }
    match p.items.iter().position(|i| i.status == Status::InProgress) {
        Some(i) => format!("Plan updated: step {} of {n} is in progress.", i + 1),
        None => format!("Plan updated: no step in progress ({n} steps)."),
    }
}

/// "1. [done] text" lines, for showing a session the current list.
/// Done (and orange) first, then in progress, then not started; stable within each group.
pub fn sort_items(p: &mut Project) {
    p.items.sort_by_key(|i| match i.status {
        Status::Completed | Status::Review => 0,
        Status::InProgress => 1,
        Status::Pending => 2,
    });
}

/// Enforce the display order on every project (called before each redraw).
pub fn normalize_order() {
    let mut st = lock();
    // cards folded into a leader's arrow come back as soon as the leader is no longer collapsed
    let open: Vec<String> = st.projects.iter().filter(|p| p.collapsed.is_some()).map(|p| p.name.clone()).collect();
    for p in st.projects.iter_mut() {
        if p.collapsed_with.as_ref().map_or(false, |l| !open.contains(l)) {
            p.collapsed_with = None;
        }
    }
    for p in st.projects.iter_mut() {
        sort_items(p);
    }
}

pub fn plan_text(p: &Project) -> String {
    p.items
        .iter()
        .enumerate()
        .map(|(i, it)| {
            let s = match it.status {
                Status::Pending => "pending",
                Status::InProgress => "in progress",
                Status::Completed => "done",
                Status::Review => "orange (needs review)",
            };
            format!("{}. [{}] {}", i + 1, s, it.content)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn update_plan(args: &Value) -> Result<String, String> {
    let name = project_name(args);
    let mut st = lock();
    let p = st.project_mut(&name);
    let clicked = p.answer.take();
    let notes = std::mem::take(&mut p.notes);
    if !p.listed {
        p.listed = true; // a session is using it again: back on screen and in the list
        p.hidden = false;
        p.collapsed = None;
        p.collapsed_with = None;
    }
    let mut shown_new = false;

    if let Some(items) = args.get("items") {
        let title: String = args.get("title").and_then(Value::as_str).unwrap_or("").trim().chars().take(28).collect();
        if title.is_empty() {
            return Err("title is required with items: give this project a quick short title (2-4 words, e.g. \"Overlay app\")".into());
        }
        if p.user_dirty {
            p.user_dirty = false;
            let mut m = String::from("Not applied: the user changed this list in the overlay since your last update. Their changes are deliberate, so keep them.");
            for n in &notes {
                m.push(' ');
                m.push_str(n);
            }
            if let Some(a) = &clicked {
                m.push_str(&format!(" The user clicked \"{a}\" in the overlay."));
            }
            if !notes.iter().any(|n| n.contains("Current plan")) {
                m.push_str("\nCurrent plan:\n");
                m.push_str(&plan_text(p));
            }
            m.push_str("\nSend your plan again (items) with their order and states kept.");
            return Err(m);
        }
        p.title = title;
        let arr = items.as_array().ok_or("items must be an array")?;
        if arr.is_empty() || arr.len() > 12 {
            return Err("items needs between 1 and 12 steps".into());
        }
        let mut new_items = Vec::new();
        for it in arr {
            let content = it
                .get("content")
                .and_then(Value::as_str)
                .ok_or("every item needs a content string")?
                .to_string();
            let status = it
                .get("status")
                .and_then(Value::as_str)
                .and_then(parse_status)
                .ok_or("every item needs status pending, in_progress, completed or review")?;
            new_items.push(Item { content, status });
        }
        p.items = new_items;
        p.intro = args.get("intro").and_then(Value::as_str).unwrap_or("").to_string();
        p.recap = None;
        p.ask = None;
        p.actions.clear();
        shown_new = true;
    }

    if args.get("items").is_none() {
        if let Some(t) = args.get("title").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()) {
            p.title = t.chars().take(28).collect();
        }
    }
    let n = p.items.len();
    if args.get("advance").and_then(Value::as_bool) == Some(true) {
        if n == 0 {
            return Err("no plan to advance; send items first".into());
        }
        if let Some(i) = p.items.iter().position(|i| i.status == Status::InProgress) {
            p.items[i].status = Status::Completed;
        }
        if let Some(q) = p.items.iter().position(|i| i.status == Status::Pending) {
            p.items[q].status = Status::InProgress;
        }
    }
    if let Some(done) = args.get("done").and_then(Value::as_array) {
        for d in done {
            let k = d.as_u64().ok_or("done takes 1-based step numbers")? as usize;
            if k == 0 || k > n {
                return Err(format!("done: step {k} does not exist ({n} steps)"));
            }
            p.items[k - 1].status = Status::Completed;
        }
    }
    if let Some(start) = args.get("start").and_then(Value::as_u64) {
        let k = start as usize;
        if k == 0 || k > n {
            return Err(format!("start: step {k} does not exist ({n} steps)"));
        }
        p.items[k - 1].status = Status::InProgress;
    }

    // Always show done (and orange) first, then in progress, then not started; stable within each group.
    sort_items(p);

    let mut msg = if shown_new { format!("Plan shown ({n} steps).") } else { describe(p) };
    if let Some(a) = clicked {
        msg.push_str(&format!(" The user clicked \"{a}\" in the overlay."));
    }
    for n in &notes {
        msg.push(' ');
        msg.push_str(n);
    }
    Ok(msg)
}

fn wrap_up(args: &Value) -> Result<String, String> {
    let recap = args.get("recap").and_then(Value::as_str).ok_or("recap is required")?.to_string();
    let name = project_name(args);
    let mut st = lock();
    let p = st.project_mut(&name);
    let clicked = p.answer.take();
    let notes = std::mem::take(&mut p.notes);
    if !p.listed {
        p.listed = true; // a session is using it again: back on screen and in the list
        p.hidden = false;
        p.collapsed = None;
        p.collapsed_with = None;
    }
    for it in p.items.iter_mut() {
        if it.status == Status::InProgress {
            it.status = Status::Completed;
        }
    }
    sort_items(p);
    p.recap = Some(recap);
    p.ask = args
        .get("ask")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let acts: Vec<(String, bool)> = args
        .get("actions")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    let label = x.get("label").and_then(Value::as_str).or_else(|| x.as_str())?.to_string();
                    Some((label, x.get("keep").and_then(Value::as_bool).unwrap_or(false)))
                })
                .take(5)
                .collect()
        })
        .unwrap_or_default();
    let state_mode = args.get("mode").and_then(Value::as_str) == Some("state");
    p.state_mode = state_mode;
    let acts: Vec<(String, bool)> = if state_mode { acts } else { acts.into_iter().take(2).collect() };
    p.actions = acts.iter().map(|a| a.0.clone()).collect();
    p.keep = acts.iter().map(|a| a.1).collect();
    if p.ask.is_none() && !state_mode {
        p.actions.clear();
        p.keep.clear();
    }
    if state_mode {
        let want = args.get("selected").and_then(Value::as_str).map(str::to_string).or_else(|| p.selected.clone());
        p.selected = want.filter(|w| p.actions.contains(w));
    } else {
        p.selected = None;
    }
    let mut msg: String = if state_mode { "State buttons shown.".into() } else if p.ask.is_some() { "Next-step box shown with your question.".into() } else { "Recap shown; no question box (nothing pending).".into() };
    if let Some(a) = clicked {
        msg.push_str(&format!(" The user clicked \"{a}\" in the overlay."));
    }
    for n in &notes {
        msg.push(' ');
        msg.push_str(n);
    }
    Ok(msg)
}

fn overlay_control(args: &Value) -> Result<String, String> {
    let action = args.get("action").and_then(Value::as_str).ok_or("action is required")?;
    let target = args.get("project").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let mut st = lock();
    let hit = |p: &Project| target.map_or(true, |t| p.name == t);
    match action {
        "show" => {
            for p in st.projects.iter_mut().filter(|p| hit(p)) {
                p.hidden = false;
                p.collapsed = None;
                p.collapsed_with = None;
            }
        }
        "hide" => match target {
            Some(t) => close_project(&mut st, t, true),
            None => st.projects.iter_mut().for_each(|p| p.hidden = true),
        },
        "remove" => {
            let names: Vec<String> = st.projects.iter().filter(|p| hit(p)).map(|p| p.name.clone()).collect();
            for n in &names {
                close_project(&mut st, n, false);
            }
            st.projects.retain(|p| !names.contains(&p.name));
        }
        "clear" => {
            let names: Vec<String> = st.projects.iter().filter(|p| hit(p)).map(|p| p.name.clone()).collect();
            for n in &names {
                close_project(&mut st, n, false);
                st.project_mut(n).clear_content();
            }
        }
        "answer" => {
            let a = st.projects.iter().filter(|p| hit(p)).find_map(|p| p.answer.clone());
            return Ok(match a {
                Some(a) => format!("The user clicked \"{a}\" in the overlay."),
                None => "No button clicked yet.".into(),
            });
        }
        "quit" => {} // handled in call_tool after the state is saved
        "click_through" => st.click_through = args.get("enabled").and_then(Value::as_bool).unwrap_or(true),
        "spacing" => {
            let v = args.get("value").and_then(Value::as_i64).ok_or("spacing needs a value (0-64)")?;
            st.margin = v.clamp(0, 64) as i32;
        }
        "carry" => {
            st.carry_right = match args.get("side").and_then(Value::as_str) {
                Some("left") => false,
                Some("right") => true,
                _ => return Err("side must be left or right".into()),
            };
        }
        "snap_radius" => {
            let v = args.get("value").and_then(Value::as_i64).ok_or("snap_radius needs a value (0-80)")?;
            st.snap = v.clamp(0, 80) as i32;
        }
        "move" => {
            let c = match args.get("corner").and_then(Value::as_str) {
                Some("top_left") => Corner::TopLeft,
                Some("top_right") => Corner::TopRight,
                Some("bottom_left") => Corner::BottomLeft,
                Some("bottom_right") => Corner::BottomRight,
                _ => return Err("corner must be top_left, top_right, bottom_left or bottom_right".into()),
            };
            st.corner = c;
            for p in st.projects.iter_mut().filter(|p| hit(p)) {
                p.placement = None;
                p.collapsed = None;
                p.collapsed_with = None;
                p.attach = None;
            }
        }
        other => return Err(format!("unknown action '{other}'")),
    }
    Ok(format!("Overlay: {action} done."))
}

/// Blocks until the user clicks a button on the project's card (or the timeout passes). Does not
/// hold the state lock while waiting. The click is consumed, so it is reported only once.
fn wait_answer(args: &Value) -> Result<String, String> {
    let project = args.get("project").and_then(Value::as_str).map(str::to_string);
    let secs = args.get("timeout").and_then(Value::as_u64).unwrap_or(60).clamp(1, 600);
    let end = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        {
            let mut st = lock();
            for p in st.projects.iter_mut().filter(|p| project.as_deref().map_or(true, |n| n == p.name)) {
                if let Some(a) = p.answer.take() {
                    drop(st);
                    save();
                    crate::ui::request_refresh();
                    return Ok(format!("The user clicked \"{a}\" in the overlay."));
                }
            }
        }
        if std::time::Instant::now() >= end {
            return Ok("No button clicked yet (timed out).".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
}

pub fn call_tool(name: &str, args: &Value) -> Result<String, String> {
    if name == "overlay_control" && args.get("action").and_then(Value::as_str) == Some("wait_answer") {
        return wait_answer(args);
    }
    let r = match name {
        "update_plan" => update_plan(args),
        "wrap_up" => wrap_up(args),
        "overlay_control" => overlay_control(args),
        _ => Err(format!("unknown tool '{name}'")),
    };
    if r.is_ok() {
        save(); // plans survive restarts of the overlay
        if name == "overlay_control" && args.get("action").and_then(Value::as_str) == Some("quit") {
            crate::ui::request_quit();
        } else {
            crate::ui::request_refresh();
        }
    }
    r
}

// ------------------------------------------------------------ persistence

fn settings_path() -> Option<std::path::PathBuf> {
    if let Ok(d) = std::env::var("CLAUDE_OVERLAY_DIR") {
        return Some(std::path::PathBuf::from(d).join("settings.json"));
    }
    Some(std::env::current_exe().ok()?.parent()?.join("settings.json"))
}

fn enc_status(s: Status) -> &'static str {
    match s {
        Status::Pending => "pending",
        Status::InProgress => "in_progress",
        Status::Completed => "completed",
        Status::Review => "review",
    }
}
fn enc_rel(r: Rel) -> &'static str {
    match r {
        Rel::Below => "below",
        Rel::Above => "above",
        Rel::Left => "left",
        Rel::Right => "right",
    }
}
fn enc_h(h: HSnap) -> &'static str {
    match h {
        HSnap::None => "none",
        HSnap::Left => "left",
        HSnap::Right => "right",
    }
}
fn enc_v(v: VSnap) -> &'static str {
    match v {
        VSnap::None => "none",
        VSnap::Top => "top",
        VSnap::Bottom => "bottom",
    }
}
fn enc_edge(e: Edge) -> &'static str {
    match e {
        Edge::Left => "left",
        Edge::Right => "right",
        Edge::Top => "top",
        Edge::Bottom => "bottom",
    }
}
fn enc_corner(c: Corner) -> &'static str {
    match c {
        Corner::TopLeft => "top_left",
        Corner::TopRight => "top_right",
        Corner::BottomLeft => "bottom_left",
        Corner::BottomRight => "bottom_right",
    }
}

/// Persists settings and per-project placement (never plan content).
pub fn save() {
    let st = snapshot();
    let mut projects = Map::new();
    for p in &st.projects {
        if !p.hidden && p.placement.is_none() && p.collapsed.is_none() && p.attach.is_none() && !p.has_content() {
            continue;
        }
        let mut o = Map::new();
        o.insert("hidden".into(), json!(p.hidden));
        o.insert("listed".into(), json!(p.listed));
        if p.has_content() {
            let items: Vec<Value> = p.items.iter().map(|i| json!({"content": i.content, "status": enc_status(i.status)})).collect();
            o.insert(
                "content".into(),
                json!({"title": p.title, "intro": p.intro, "items": items, "recap": p.recap, "ask": p.ask, "actions": p.actions, "keep": p.keep, "state_mode": p.state_mode, "selected": p.selected}),
            );
        }
        if let Some(pl) = p.placement {
            o.insert("placement".into(), json!({"x": pl.x, "y": pl.y, "h": enc_h(pl.h), "v": enc_v(pl.v)}));
        }
        if let Some(c) = p.collapsed {
            o.insert("collapsed".into(), json!({"edge": enc_edge(c.edge), "at": c.at, "pos": c.pos}));
        }
        if let Some(l) = &p.collapsed_with {
            o.insert("collapsed_with".into(), json!(l));
        }
        if let Some(a) = &p.attach {
            o.insert("attach".into(), json!({"to": a.to, "rel": enc_rel(a.rel)}));
        }
        projects.insert(p.name.clone(), Value::Object(o));
    }
    let doc = json!({
        "margin": st.margin,
        "snap": st.snap,
        "carry_right": st.carry_right,
        "click_through": st.click_through,
        "corner": enc_corner(st.corner),
        "projects": projects
    });
    if let Some(path) = settings_path() {
        let _ = std::fs::write(path, serde_json::to_string_pretty(&doc).unwrap_or_default());
    }
}

pub fn load() {
    let Some(path) = settings_path() else { return };
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let Ok(doc) = serde_json::from_str::<Value>(&text) else { return };
    let mut st = lock();
    if let Some(m) = doc["margin"].as_i64() {
        st.margin = m.clamp(0, 64) as i32;
    }
    if let Some(v) = doc["snap"].as_i64() {
        st.snap = v.clamp(0, 80) as i32;
    }
    st.carry_right = doc["carry_right"].as_bool().unwrap_or(false);
    st.click_through = doc["click_through"].as_bool().unwrap_or(false);
    st.corner = match doc["corner"].as_str() {
        Some("top_left") => Corner::TopLeft,
        Some("bottom_left") => Corner::BottomLeft,
        Some("bottom_right") => Corner::BottomRight,
        _ => Corner::TopRight,
    };
    if let Some(obj) = doc["projects"].as_object() {
        for (name, v) in obj {
            let p = st.project_mut(name);
            p.hidden = v["hidden"].as_bool().unwrap_or(false);
            p.listed = v["listed"].as_bool().unwrap_or(true);
            p.collapsed_with = v["collapsed_with"].as_str().map(str::to_string);
            if let Some(c) = v.get("content") {
                p.title = c["title"].as_str().unwrap_or("").to_string();
                p.intro = c["intro"].as_str().unwrap_or("").to_string();
                p.items = c["items"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|i| Some(Item { content: i["content"].as_str()?.to_string(), status: parse_status(i["status"].as_str()?)? }))
                            .collect()
                    })
                    .unwrap_or_default();
                p.recap = c["recap"].as_str().map(str::to_string);
                p.ask = c["ask"].as_str().map(str::to_string);
                p.actions = c["actions"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
                p.keep = c["keep"].as_array().map(|a| a.iter().map(|x| x.as_bool().unwrap_or(false)).collect()).unwrap_or_default();
                p.state_mode = c["state_mode"].as_bool().unwrap_or(false);
                p.selected = c["selected"].as_str().map(str::to_string);
            }
            if let Some(pl) = v.get("placement") {
                p.placement = Some(Placement {
                    x: pl["x"].as_i64().unwrap_or(0) as i32,
                    y: pl["y"].as_i64().unwrap_or(0) as i32,
                    h: match pl["h"].as_str() {
                        Some("left") => HSnap::Left,
                        Some("right") => HSnap::Right,
                        _ => HSnap::None,
                    },
                    v: match pl["v"].as_str() {
                        Some("top") => VSnap::Top,
                        Some("bottom") => VSnap::Bottom,
                        _ => VSnap::None,
                    },
                });
            }
            if let Some(a) = v.get("attach") {
                if let Some(to) = a["to"].as_str() {
                    let rel = match a["rel"].as_str() {
                        Some("above") => Rel::Above,
                        Some("left") => Rel::Left,
                        Some("right") => Rel::Right,
                        _ => Rel::Below,
                    };
                    p.attach = Some(Attach { to: to.to_string(), rel });
                }
            }
            if let Some(c) = v.get("collapsed") {
                let edge = match c["edge"].as_str() {
                    Some("left") => Some(Edge::Left),
                    Some("right") => Some(Edge::Right),
                    Some("top") => Some(Edge::Top),
                    Some("bottom") => Some(Edge::Bottom),
                    _ => None,
                };
                if let Some(edge) = edge {
                    p.collapsed = Some(Collapsed { edge, at: c["at"].as_i64().unwrap_or(0) as i32, pos: c["pos"].as_i64().unwrap_or(0) as i32 });
                }
            }
        }
    }
}

// ----------------------------------------------------------------- server

/// Accepts one JSON object per line: {"tool": "...", "args": {...}} and answers
/// with {"ok": bool, "text": "..."}.
pub fn serve(listener: TcpListener) {
    for conn in listener.incoming().flatten() {
        std::thread::spawn(move || handle(conn));
    }
}

fn handle(conn: TcpStream) {
    let _ = conn.set_nodelay(true);
    let Ok(mut out) = conn.try_clone() else { return };
    for line in BufReader::new(conn).lines().map_while(Result::ok) {
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(v) => {
                let tool = v.get("tool").and_then(Value::as_str).unwrap_or("");
                let args = v.get("args").cloned().unwrap_or_else(|| json!({}));
                match call_tool(tool, &args) {
                    Ok(t) => json!({"ok": true, "text": t}),
                    Err(e) => json!({"ok": false, "text": e}),
                }
            }
            Err(e) => json!({"ok": false, "text": format!("bad request: {e}")}),
        };
        if writeln!(out, "{reply}").is_err() {
            break;
        }
    }
}

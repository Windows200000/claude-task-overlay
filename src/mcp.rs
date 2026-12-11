//! `claude-overlay.exe --mcp`: a stdio MCP server that forwards tool calls to the
//! running overlay (starting it first if needed).

use crate::state::port;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::os::windows::ffi::OsStrExt;
use windows::core::{w, PCWSTR};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use std::time::{Duration, Instant};

fn tools() -> Value {
    json!([
      {
        "name": "update_plan",
        "description": "Keep the task list the overlay shows on the user's screen while you work. Every request that edits files or runs more than one command gets one (implement-and-test, investigate-then-fix, anything the user listed); only a single-command answer or pure conversation does not. \
Never spend a message on this tool alone: send it IN THE SAME MESSAGE as another tool call (in parallel), so it costs no extra round trip. \
- First call: with the VERY FIRST tool call of the turn, even one that only reads or lists files: {\"title\", \"intro\", \"items\"}, the whole plan in order (title is required: a quick short project title), short imperative phrases (at most ~7 words, no numbering), the step you are starting \"in_progress\", the rest \"pending\". If you must look around first, make \"Look at how X is set up\" step one and refine the list once you know. \
- Next step: {\"advance\": true} alongside the call that begins it (completes the in_progress step, starts the next pending one); after the last step, advance alongside wrap_up. \
- Out of order: {\"done\": [2], \"start\": 4} (1-based). \
- Plan changed, including right after the user interrupts or sends a new instruction mid-task: {\"items\"} again, the new whole list, so the shown list never shows an abandoned plan. \
Keep exactly one step in_progress while working and none when everything is done. Do not also write the plan as a numbered list in your message: the overlay list is the plan. \
The user can click a completed task in the overlay to turn it orange (needs review) and click an orange one to turn it done. That is a deliberate decision by the user: take it as given, never undo it, and never ask again about items they ticked off or left orange (the tool result tells you what they changed). The user can also drag not-yet-started tasks to reorder them. If the user changed the list since your last update, your next full {items} update is refused once and returns the current list: send your plan again keeping their order and states, so you never overwrite what they did.",
        "inputSchema": {
          "type": "object",
          "properties": {
            "project": {"type": "string", "description": "Name of the project this work belongs to, e.g. the working folder name. Each project gets its own card on screen. Defaults to \"default\"."},
            "title": {"type": "string", "description": "REQUIRED with items: a quick short title for this project (2-4 words), shown in the card header."},
            "intro": {"type": "string", "description": "One short sentence telling the user what you are about to do; shown above the list. Used with items."},
            "items": {
              "type": "array", "minItems": 1, "maxItems": 12,
              "description": "The whole plan, in order; replaces the previous list.",
              "items": {
                "type": "object",
                "properties": {
                  "content": {"type": "string"},
                  "status": {"type": "string", "enum": ["pending", "in_progress", "completed", "review"], "description": "review = basically done, but the user needs to look at it (shown with an i)"}
                },
                "required": ["content", "status"]
              }
            },
            "advance": {"type": "boolean", "description": "Complete the in_progress step and start the next pending one."},
            "done": {"type": "array", "items": {"type": "number"}, "description": "1-based steps to mark completed."},
            "start": {"type": "number", "description": "1-based step to mark in_progress."},
            "scope": {"type": "string", "enum": ["first_task", "continuation", "new_task"], "description": "Accepted for compatibility; the overlay ignores it."}
          }
        }
      },
      {
        "name": "wrap_up",
        "description": "Fill the \"next step\" box the overlay shows at the end of your turn: a two-or-three-sentence recap and, when this turn leaves the user a decision to make or a step to take, one question and buttons that answer it; a turn with nothing pending is the recap alone. Call it once in EVERY turn in which you kept a task list, changed files, ran commands, or completed multi-step work: when this turn's work is done, before any closing message (it also checks off the task list). Skip it for short answers and pure conversation. Your closing message is ordinary text right after this call, your answer to the user in full, which the recap never replaces. Buttons: by default the question and buttons disappear once the user clicks one; send {\"label\", \"keep\": true} to keep them on screen. A click is handed to you with your next update_plan or wrap_up result.",
        "inputSchema": {
          "type": "object",
          "properties": {
            "project": {"type": "string", "description": "Project name, as used in update_plan."},
            "recap": {"type": "string", "description": "Two or three short sentences (at most 300 characters): what is now true or changed, then where it stands, including what is not done or not verified. No recommendation here."},
            "ask": {"type": "string", "description": "The one question (at most 100 characters) when the next move is the user's call: a choice of approach, a go-ahead, an approval. Just that one decision in one short sentence, with no reason or recommendation and without listing the options the buttons give. Omit it, and actions, when nothing waits on the user."},
            "actions": {
              "type": "array", "maxItems": 5,
              "description": "1-2 buttons (up to 5 in state mode) that answer the ask, recommendation first (the first is the primary button). Labels are 1-3 words, e.g. \"Yes, fix it\" or \"Not now\".",
              "items": {"type": "object", "properties": {"label": {"type": "string"}, "keep": {"type": "boolean", "description": "true: the buttons stay after a click. Default false: the question and buttons disappear once clicked."}}, "required": ["label"]}
            },
            "mode": {"type": "string", "enum": ["answer", "state"], "description": "answer (default): buttons answer the ask and disappear once clicked. state: 2-5 buttons that act as a state selector: one stays highlighted, the user can switch it any time, they never disappear; ask is then an optional label."},
            "selected": {"type": "string", "description": "State mode: the label that starts highlighted."},
            "blocked": {"type": "boolean", "description": "True when your work stops here until the user answers."}
          },
          "required": ["recap"]
        }
      },
      {
        "name": "overlay_control",
        "description": "Control the overlay window itself: show, hide, clear the plan, make it click-through, or move it to a screen corner.",
        "inputSchema": {
          "type": "object",
          "properties": {
            "action": {"type": "string", "enum": ["show", "hide", "clear", "click_through", "move", "spacing", "snap_radius", "carry", "answer", "wait_answer", "remove", "quit"]},
            "project": {"type": "string", "description": "For show, hide, clear and move: limit to this project. Omit for all projects."},
            "value": {"type": "number", "description": "For spacing: gap to the screen edges in pixels (0-64). For snap_radius: how close a dragged card must get to snap, in pixels (0-80)."},
            "enabled": {"type": "boolean", "description": "For click_through: true lets mouse clicks pass through the overlay."},
            "corner": {"type": "string", "enum": ["top_left", "top_right", "bottom_left", "bottom_right"], "description": "For move."},
            "side": {"type": "string", "enum": ["left", "right"], "description": "For carry: which side neighbours move along when a card is dragged (cards below always do)."},
            "timeout": {"type": "number", "description": "For wait_answer: seconds to wait (1-600, default 60). It returns the moment the user clicks a button, so run it in the background to be told immediately."}
          },
          "required": ["action"]
        }
      }
    ])
}

fn connect() -> Option<TcpStream> {
    TcpStream::connect_timeout(
        &format!("127.0.0.1:{}", port()).parse().ok()?,
        Duration::from_millis(300),
    )
    .ok()
}

/// Connects to the overlay, launching it (detached, no console) if it is not running.
fn connect_or_launch() -> Option<TcpStream> {
    if let Some(c) = connect() {
        return Some(c);
    }
    if let Ok(exe) = std::env::current_exe() {
        // ShellExecute does not inherit our stdin/stdout pipes, unlike Command::spawn.
        let path: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe {
            ShellExecuteW(None, w!("open"), PCWSTR(path.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
        }
    }
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(6) {
        std::thread::sleep(Duration::from_millis(150));
        if let Some(c) = connect() {
            return Some(c);
        }
    }
    None
}

fn forward(tool: &str, args: &Value) -> Result<String, String> {
    let mut conn = connect_or_launch().ok_or("could not reach or start the overlay")?;
    let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
    writeln!(conn, "{}", json!({"tool": tool, "args": args})).map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(conn).read_line(&mut line).map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
    let text = v["text"].as_str().unwrap_or("").to_string();
    if v["ok"].as_bool() == Some(true) { Ok(text) } else { Err(text) }
}

pub fn run() {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines().map_while(Result::ok) {
        let Ok(req) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(id) = req.get("id").cloned() else { continue }; // notifications need no reply
        let method = req["method"].as_str().unwrap_or("");
        let result: Result<Value, (i32, String)> = match method {
            "initialize" => Ok(json!({
                "protocolVersion": req["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "claude-overlay", "version": env!("CARGO_PKG_VERSION")}
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": tools()})),
            "tools/call" => {
                let name = req["params"]["name"].as_str().unwrap_or("");
                let args = req["params"].get("arguments").cloned().unwrap_or_else(|| json!({}));
                let (text, is_err) = match forward(name, &args) {
                    Ok(t) => (t, false),
                    Err(e) => (e, true),
                };
                Ok(json!({"content": [{"type": "text", "text": text}], "isError": is_err}))
            }
            _ => Err((-32601, format!("method not found: {method}"))),
        };
        let reply = match result {
            Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
            Err((code, message)) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
            }
        };
        let _ = writeln!(stdout, "{reply}");
        let _ = stdout.flush();
    }
}

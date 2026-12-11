# claude-task-overlay

A tiny always-on-top task list for Windows that Claude drives over MCP. It lives in the
system tray and draws a translucent, terminal-style card per project, so you can see what
each Claude session is doing without switching windows.

Written in Rust with the raw Win32 API and GDI+ (no UI framework). About 330 KB, no runtime.

## Features

- **One card per project**, each with a short title, an intro line, and a task list with
  states: pending (dashed ring), in progress (spinner), completed (check) and review
  (amber **i**: basically done, needs your look).
- **Always on top**, narrow, translucent black, sharp corners; never steals focus.
- **Close button (x)** on every card. Hidden projects come back from the tray menu.
- **Snapping**: cards snap to screen edges and corners (spacing is a setting) and to each
  other, left/right and top/bottom. Snapped cards merge visually (no border between them).
- **Group drag**: dragging a card carries everything glued below it, plus side neighbours on
  one side (tray menu, **Drag carries**: left or right). The rest stay behind, so dragging a lower card splits
  the stack.
- **Collapse to an arrow**: drag a card off screen and it shrinks to a small pixel-art arrow
  where the cursor left the screen. Click the arrow to bring it back. Cards dragged off screen together fold into one arrow.
- **Clickable**: click a done or review task to toggle it between the two. Buttons from
  `wrap_up` highlight on hover.
- **Reorder and guard**: drag a pending task to reorder it. After you toggle or reorder a task, Claude's next full `update_plan` is refused once and returns the current list, so your change is not overwritten.
- **Tray menu**: a terminal-style window. Each project has an X that removes it from the list (kept in the background; a session using the project brings it back). Also show/hide all, edge spacing, snap radius, drag carries, click-through, reset positions, restart (relaunches the overlay with all state kept), quit.
- **State survives restarts**: plans and positions are saved to `settings.json` next to the
  exe, and `--replace` hands over from a running instance without losing anything.

## Build

```powershell
cargo build --release
```

The binary is `target/release/claude-overlay.exe`.

## Use it from Claude

Register it as an MCP server (user scope), pointing at wherever you put the exe:

```powershell
claude mcp add --scope user claude-overlay -- C:\path\to\claude-overlay.exe --mcp
```

`--mcp` runs a stdio MCP server that starts the overlay on first use and forwards calls to it.
Then tell your sessions to use it, for example in `CLAUDE.md`:

> Use the claude-overlay tools for your task list: `update_plan` with `project` set to the
> folder name and a short `title`, `advance` as you go, and `wrap_up` at the end of each turn.

### Tools

| Tool | Purpose |
| --- | --- |
| `update_plan` | `project`, `title` (required with `items`), `intro`, `items` (`content` + `status`: `pending`, `in_progress`, `completed`, `review`), `advance`, `done: [n]`, `start: n` |
| `wrap_up` | `recap`, optional `ask` and `actions` (buttons: `label`, `keep`; with `keep: true` they stay after a click, otherwise question and buttons disappear); checks off the step in progress. mode: "state" shows 2-5 state buttons, one stays highlighted, clicks switch it and are reported to Claude; the default question buttons disappear after a click |
| `overlay_control` | `show`, `hide`, `clear`, `click_through`, `move` (corner), `spacing`, `snap_radius`, `carry` (`side`: left/right), `answer` (read the clicked button), `wait_answer` (`timeout` seconds), `remove`, `quit`; optional `project` |

Without a `project` the card is called `default`.

## Files and settings

- `settings.json` (next to the exe, git-ignored): spacing, snap radius, click-through, default
  corner, and per-project plan content, placement and hidden state.
- `CLAUDE_OVERLAY_PORT` and `CLAUDE_OVERLAY_DIR` override the control port (default `47615`)
  and the settings folder. Handy for testing without touching a running overlay.
- `claude-overlay.exe --replace` asks a running overlay to save and quit, then takes over.

## Security note

The overlay listens on `127.0.0.1:47615`. Any local program can send it plans to display. It
can only draw text; there is nothing to execute and it is not reachable from the network.

## Requirements

Windows 10/11, x64. Rust (stable, MSVC toolchain) to build.

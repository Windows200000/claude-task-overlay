#![windows_subsystem = "windows"]

mod mcp;
mod state;
mod ui;

use std::net::{TcpListener, TcpStream};
use std::io::Write;
use std::time::{Duration, Instant};

/// Asks a running overlay to save its state and quit, then waits for the port to free up.
fn replace_running() -> Option<TcpListener> {
    let addr = ("127.0.0.1", state::port());
    if let Ok(mut c) = TcpStream::connect(addr) {
        let _ = writeln!(c, r#"{{"tool":"overlay_control","args":{{"action":"quit"}}}}"#);
    }
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(5) {
        if let Ok(l) = TcpListener::bind(addr) {
            return Some(l);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--mcp") {
        mcp::run();
        return;
    }
    // Single instance: whoever owns the control port is the overlay.
    let listener = match TcpListener::bind(("127.0.0.1", state::port())) {
        Ok(l) => l,
        Err(_) if args.iter().any(|a| a == "--replace") => match replace_running() {
            Some(l) => l,
            None => return,
        },
        Err(_) => return,
    };
    state::load();
    std::thread::spawn(move || state::serve(listener));
    ui::run();
}

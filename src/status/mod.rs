//! The launch status screen: what's happening between pressing Play and the game appearing, and
//! what went wrong if it doesn't. It's the only thing that can be seen in Game Mode, where desktop
//! notifications aren't shown.
//!
//! It runs as a second process (`bnet-launcher status`), so nothing that goes wrong with drawing
//! can take the launch down with it, and closing it is always immediate. The launcher writes one
//! JSON `Screen` per line to its input; it answers with one line per button pressed.

mod pad;
mod window;

use std::io::{BufRead as _, BufReader, Write as _};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError, channel};
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub use window::run;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Button {
    Show,
    Cancel,
    Retry,
    Close,
}

impl Button {
    fn label(self) -> &'static str {
        match self {
            Button::Show => "Show Battle.net",
            Button::Cancel => "Cancel",
            Button::Retry => "Try again",
            Button::Close => "Close",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Screen {
    /// The game's name.
    pub game: String,
    pub headline: String,
    pub detail: String,
    /// Shows a progress bar: a moving one, or filled to `progress` (0 to 1) if that's known.
    pub busy: bool,
    pub progress: Option<f64>,
    /// The last one is also what the B button, Escape and closing the window do.
    pub buttons: Vec<Button>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum Reply {
    /// The window has been drawn.
    Ready,
    Pressed(Button),
}

struct Open {
    child: Child,
    stdin: ChildStdin,
    replies: Receiver<Reply>,
}

/// The launcher's side of the status screen. Every call is safe when there's no window: it just
/// does nothing.
pub struct Status {
    open: Option<Open>,
    shown: Option<Screen>,
    /// Couldn't be opened, or was turned off.
    unavailable: bool,
}

impl Status {
    pub fn new(enabled: bool) -> Self {
        Status {
            open: None,
            shown: None,
            unavailable: !enabled,
        }
    }

    /// Shows `screen`, opening the window if it isn't.
    pub fn show(&mut self, screen: &Screen) {
        if self.unavailable || (self.open.is_some() && self.shown.as_ref() == Some(screen)) {
            return;
        }
        if self.open.is_none() {
            match open() {
                Ok(o) => self.open = Some(o),
                Err(e) => {
                    crate::run::log(&format!("No status screen: {e}"));
                    self.unavailable = true;
                    return;
                }
            }
        }
        if let Some(o) = &mut self.open {
            let line = serde_json::to_string(screen).expect("a screen is valid JSON");
            if writeln!(o.stdin, "{line}").is_err() {
                self.lost();
                return;
            }
        }
        self.shown = Some(screen.clone());
    }

    /// The button pressed since the last call, if any. The window closes itself when one is.
    pub fn pressed(&mut self) -> Option<Button> {
        loop {
            match self.open.as_ref()?.replies.try_recv() {
                Ok(Reply::Pressed(b)) => {
                    self.close();
                    return Some(b);
                }
                Ok(Reply::Ready) => {}
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => {
                    self.lost();
                    return None;
                }
            }
        }
    }

    /// Shows `screen` and waits for an answer. None if it can't be shown, or nobody answers.
    pub fn ask(&mut self, screen: &Screen, patience: Duration) -> Option<Button> {
        // A new window, so that it comes to the front and is known to have really been drawn.
        self.close();
        self.show(screen);
        let mut wait = Duration::from_secs(15);
        loop {
            match self.open.as_ref()?.replies.recv_timeout(wait) {
                Ok(Reply::Pressed(b)) => {
                    self.close();
                    return Some(b);
                }
                Ok(Reply::Ready) => wait = patience,
                Err(RecvTimeoutError::Timeout) if wait == patience => {
                    self.close();
                    return screen.buttons.last().copied();
                }
                Err(_) => {
                    self.lost();
                    return None;
                }
            }
        }
    }

    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    pub fn close(&mut self) {
        if let Some(mut o) = self.open.take() {
            let _ = o.child.kill();
            let _ = o.child.wait();
        }
        self.shown = None;
    }

    /// The window went away without a button being pressed, which only happens when it crashed.
    fn lost(&mut self) {
        crate::run::log("The status screen closed unexpectedly");
        self.close();
        self.unavailable = true;
    }
}

impl Drop for Status {
    fn drop(&mut self) {
        self.close();
    }
}

fn open() -> std::io::Result<Open> {
    let mut child = Command::new(std::env::current_exe()?)
        .arg("status")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let stdin = child.stdin.take().expect("piped");
    let stdout = child.stdout.take().expect("piped");
    let (tx, replies) = channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            // Graphics drivers may print to the same place; anything else is theirs.
            if let Ok(reply) = serde_json::from_str(&line)
                && tx.send(reply).is_err()
            {
                break;
            }
        }
    });
    Ok(Open {
        child,
        stdin,
        replies,
    })
}

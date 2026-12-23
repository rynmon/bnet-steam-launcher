//! Controller buttons for the status screen: left/right, A and B. Read straight from the system
//! (evdev on Linux, XInput on Windows), so no gamepad library is needed.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use eframe::egui;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Press {
    Left,
    Right,
    Accept,
    Back,
}

/// How far a stick has to be pushed to count, out of 32767.
const STICK: i32 = 20_000;

/// Steam Input shows programs a second, virtual controller next to the real one, so one press can
/// arrive twice. The same press again this soon is that.
const ECHO: Duration = Duration::from_millis(90);

struct Out {
    tx: Sender<Press>,
    ctx: egui::Context,
    last: Option<(Press, Instant)>,
}

impl Out {
    /// False once the window is gone.
    fn send(&mut self, press: Press) -> bool {
        let now = Instant::now();
        if let Some((p, t)) = self.last
            && p == press
            && now - t < ECHO
        {
            return true;
        }
        self.last = Some((press, now));
        let sent = self.tx.send(press).is_ok();
        self.ctx.request_repaint();
        sent
    }
}

/// Starts listening in the background.
pub fn listen(ctx: egui::Context) -> Receiver<Press> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        imp::listen(Out {
            tx,
            ctx,
            last: None,
        });
    });
    rx
}

#[cfg(not(windows))]
mod imp {
    use std::collections::HashMap;
    use std::fs::File;
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::time::{Duration, Instant};

    use super::{Out, Press, STICK};

    // From linux/input-event-codes.h.
    const EV_KEY: u16 = 1;
    const EV_ABS: u16 = 3;
    const BTN_SOUTH: u16 = 0x130;
    const BTN_EAST: u16 = 0x131;
    const BTN_DPAD_UP: u16 = 0x220;
    const BTN_DPAD_DOWN: u16 = 0x221;
    const BTN_DPAD_LEFT: u16 = 0x222;
    const BTN_DPAD_RIGHT: u16 = 0x223;
    const ABS_X: u16 = 0;
    const ABS_HAT0X: u16 = 0x10;
    const ABS_HAT0Y: u16 = 0x11;

    /// `struct input_event`: a timeval, then type, code and value.
    const EVENT: usize = std::mem::size_of::<libc::input_event>();

    struct Pad {
        file: File,
        /// Which way the stick is pushed, so holding it counts once.
        stick: i32,
    }

    /// Whether a `capabilities/key` bitmap (hex words, highest first) includes the A button.
    pub(super) fn is_gamepad(keys: &str) -> bool {
        let bits = usize::BITS as usize;
        let (word, bit) = (usize::from(BTN_SOUTH) / bits, usize::from(BTN_SOUTH) % bits);
        keys.split_whitespace()
            .rev()
            .nth(word)
            .and_then(|w| usize::from_str_radix(w, 16).ok())
            .is_some_and(|w| w >> bit & 1 == 1)
    }

    pub(super) fn decode(kind: u16, code: u16, value: i32, stick: &mut i32) -> Option<Press> {
        match (kind, code, value) {
            (EV_KEY, BTN_SOUTH, 1) => Some(Press::Accept),
            (EV_KEY, BTN_EAST, 1) => Some(Press::Back),
            (EV_KEY, BTN_DPAD_LEFT | BTN_DPAD_UP, 1) => Some(Press::Left),
            (EV_KEY, BTN_DPAD_RIGHT | BTN_DPAD_DOWN, 1) => Some(Press::Right),
            (EV_ABS, ABS_HAT0X | ABS_HAT0Y, -1) => Some(Press::Left),
            (EV_ABS, ABS_HAT0X | ABS_HAT0Y, 1) => Some(Press::Right),
            (EV_ABS, ABS_X, v) => {
                let now = if v.abs() > STICK { v.signum() } else { 0 };
                let was = std::mem::replace(stick, now);
                match now {
                    -1 if was != -1 => Some(Press::Left),
                    1 if was != 1 => Some(Press::Right),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn find(pads: &mut HashMap<String, Pad>) {
        for entry in std::fs::read_dir("/sys/class/input")
            .into_iter()
            .flatten()
            .flatten()
        {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("event") || pads.contains_key(&name) {
                continue;
            }
            let keys = std::fs::read_to_string(entry.path().join("device/capabilities/key"));
            if keys.is_ok_and(|k| is_gamepad(&k))
                && let Ok(file) = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(format!("/dev/input/{name}"))
            {
                pads.insert(name, Pad { file, stick: 0 });
            }
        }
    }

    pub(super) fn listen(mut out: Out) {
        let mut pads = HashMap::new();
        let mut looked: Option<Instant> = None;
        loop {
            if looked.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
                find(&mut pads);
                looked = Some(Instant::now());
            }
            let mut presses = Vec::new();
            pads.retain(|_, pad| {
                let mut buf = [0u8; EVENT * 64];
                loop {
                    match pad.file.read(&mut buf) {
                        Ok(0) => return false,
                        Ok(n) => {
                            for e in buf[..n].as_chunks::<EVENT>().0 {
                                let tail = &e[EVENT - 8..];
                                let kind = u16::from_ne_bytes([tail[0], tail[1]]);
                                let code = u16::from_ne_bytes([tail[2], tail[3]]);
                                let value =
                                    i32::from_ne_bytes([tail[4], tail[5], tail[6], tail[7]]);
                                presses.extend(decode(kind, code, value, &mut pad.stick));
                            }
                        }
                        // Unplugged devices fail with something else.
                        Err(e) => return e.kind() == std::io::ErrorKind::WouldBlock,
                    }
                }
            });
            if presses.into_iter().any(|p| !out.send(p)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::time::{Duration, Instant};

    use windows_sys::Win32::UI::Input::XboxController::{
        XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_DPAD_DOWN, XINPUT_GAMEPAD_DPAD_LEFT,
        XINPUT_GAMEPAD_DPAD_RIGHT, XINPUT_GAMEPAD_DPAD_UP, XINPUT_STATE, XInputGetState,
    };

    use super::{Out, Press, STICK};

    const LEFT: u16 = XINPUT_GAMEPAD_DPAD_LEFT | XINPUT_GAMEPAD_DPAD_UP;
    const RIGHT: u16 = XINPUT_GAMEPAD_DPAD_RIGHT | XINPUT_GAMEPAD_DPAD_DOWN;

    fn held(slot: u32) -> Option<[bool; 4]> {
        let mut state: XINPUT_STATE = unsafe { std::mem::zeroed() };
        if unsafe { XInputGetState(slot, &mut state) } != 0 {
            return None;
        }
        let pad = state.Gamepad;
        let x = i32::from(pad.sThumbLX);
        Some([
            pad.wButtons & LEFT != 0 || x < -STICK,
            pad.wButtons & RIGHT != 0 || x > STICK,
            pad.wButtons & XINPUT_GAMEPAD_A != 0,
            pad.wButtons & XINPUT_GAMEPAD_B != 0,
        ])
    }

    pub(super) fn listen(mut out: Out) {
        // Buttons already down when a controller is first seen don't count as pressed.
        let mut was: [Option<[bool; 4]>; 4] = [None; 4];
        let mut looked: Option<Instant> = None;
        loop {
            // Asking about an empty slot is slow, so those are only checked now and then.
            let look = looked.is_none_or(|t| t.elapsed() > Duration::from_secs(2));
            if look {
                looked = Some(Instant::now());
            }
            for slot in 0..4u32 {
                let before = was[slot as usize];
                if before.is_none() && !look {
                    continue;
                }
                let now = held(slot);
                if let (Some(before), Some(now)) = (before, now) {
                    let all = [Press::Left, Press::Right, Press::Accept, Press::Back];
                    for (i, press) in all.into_iter().enumerate() {
                        if now[i] && !before[i] && !out.send(press) {
                            return;
                        }
                    }
                }
                was[slot as usize] = now;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::Press;
    use super::imp::{decode, is_gamepad};

    #[test]
    fn tells_gamepads_from_other_devices() {
        // An Xbox 360 pad (as Steam Input's virtual one), a keyboard, and a power button.
        assert!(is_gamepad("7cdb000000000000 0 0 0 0"));
        assert!(!is_gamepad(
            "1000000000007 ff9f207ac14057ff febeffdfffefffff fffffffffffffffe"
        ));
        assert!(!is_gamepad("10000000000000 0"));
    }

    #[test]
    fn holding_the_stick_counts_once() {
        let mut stick = 0;
        let mut push = |v| decode(3, 0, v, &mut stick);
        assert_eq!(push(9_000), None);
        assert_eq!(push(25_000), Some(Press::Right));
        assert_eq!(push(32_000), None);
        assert_eq!(push(0), None);
        assert_eq!(push(-25_000), Some(Press::Left));
    }

    #[test]
    fn buttons() {
        assert_eq!(decode(1, 0x130, 1, &mut 0), Some(Press::Accept));
        assert_eq!(decode(1, 0x130, 0, &mut 0), None, "letting go");
        assert_eq!(decode(3, 0x10, -1, &mut 0), Some(Press::Left));
    }
}

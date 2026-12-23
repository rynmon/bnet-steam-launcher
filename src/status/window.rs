//! Drawing the status screen (the `bnet-launcher status` process).

use std::io::{BufRead as _, Write as _};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Key, Rect, Sense, Stroke, StrokeKind, Vec2, pos2,
    vec2,
};

use super::pad::{self, Press};
use super::{Button, Reply, Screen};

const BACKGROUND: Color32 = Color32::from_rgb(14, 18, 27);
const TRACK: Color32 = Color32::from_rgb(38, 46, 62);
const ACCENT: Color32 = Color32::from_rgb(20, 142, 255);
const TEXT: Color32 = Color32::from_rgb(240, 243, 248);
const MUTED: Color32 = Color32::from_rgb(160, 170, 188);

/// Buttons ignore presses for this long after they change, so a press meant for Steam's Play
/// button or for the previous screen can't cancel anything.
const GUARD: Duration = Duration::from_millis(800);

pub fn run() -> anyhow::Result<()> {
    let full = crate::setup::in_game_mode()
        // Set by Steam for games started from Big Picture.
        || std::env::var("SteamTenfoot").is_ok_and(|v| v == "1");
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("bnet-steam-launcher")
        .with_app_id(crate::EXE_STEM)
        .with_inner_size([760.0, 460.0])
        .with_min_inner_size([480.0, 300.0])
        .with_icon(std::sync::Arc::new(
            eframe::icon_data::from_png_bytes(include_bytes!("../../assets/icon.png"))
                .expect("icon.png is a valid PNG"),
        ));
    if full {
        viewport = viewport
            .with_inner_size([1280.0, 800.0])
            .with_fullscreen(true);
    }
    let options = eframe::NativeOptions {
        viewport,
        centered: !full,
        ..Default::default()
    };
    eframe::run_native(
        "bnet-launcher-status",
        options,
        Box::new(|cc| Ok(Box::new(Window::new(&cc.egui_ctx)))),
    )
    .map_err(|e| anyhow::anyhow!("could not open the status screen: {e}"))
}

fn reply(r: &Reply) {
    let mut out = std::io::stdout().lock();
    let line = serde_json::to_string(r).expect("a reply is valid JSON");
    let _ = writeln!(out, "{line}").and_then(|()| out.flush());
}

struct Window {
    screens: Receiver<Option<Screen>>,
    presses: Receiver<Press>,
    screen: Screen,
    selected: usize,
    changed: Instant,
    ready: bool,
    in_front: Front,
}

impl Window {
    fn new(ctx: &egui::Context) -> Self {
        let (tx, screens) = channel();
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                if let Ok(screen) = serde_json::from_str(&line) {
                    let _ = tx.send(Some(screen));
                    repaint.request_repaint();
                }
            }
            // The launcher is gone.
            let _ = tx.send(None);
            repaint.request_repaint();
        });
        Window {
            screens,
            presses: pad::listen(ctx.clone()),
            screen: Screen::default(),
            selected: 0,
            changed: Instant::now(),
            ready: false,
            in_front: Front::default(),
        }
    }

    fn set(&mut self, screen: Screen) {
        if screen.buttons != self.screen.buttons {
            self.selected = 0;
            self.changed = Instant::now();
        }
        self.screen = screen;
    }

    /// What the keyboard or a controller chose this frame.
    fn input(&mut self, ctx: &egui::Context) -> Option<Button> {
        let mut presses: Vec<Press> = self.presses.try_iter().collect();
        let focused = ctx.input(|i| {
            for (key, press) in [
                (Key::ArrowLeft, Press::Left),
                (Key::ArrowUp, Press::Left),
                (Key::ArrowRight, Press::Right),
                (Key::ArrowDown, Press::Right),
                (Key::Enter, Press::Accept),
                (Key::Space, Press::Accept),
                (Key::Escape, Press::Back),
            ] {
                if i.key_pressed(key) {
                    presses.push(press);
                }
            }
            i.focused
        });
        // Controllers are read whatever is in front, so leave their input to the window that is.
        if !focused || self.changed.elapsed() < GUARD {
            return None;
        }
        let last = self.screen.buttons.len().checked_sub(1)?;
        for press in presses {
            match press {
                Press::Left => self.selected = self.selected.saturating_sub(1),
                Press::Right => self.selected = (self.selected + 1).min(last),
                Press::Accept => return self.screen.buttons.get(self.selected).copied(),
                Press::Back => return self.screen.buttons.last().copied(),
            }
        }
        None
    }

    fn draw(&mut self, ui: &mut egui::Ui) -> Option<Button> {
        let area = ui.max_rect();
        // Sized to the screen, to be readable at arm's length on a Deck and from a sofa on a TV.
        let unit = (area.height() / 460.0).min(area.width() / 760.0);
        let width = (area.width() - 80.0 * unit).min(820.0 * unit);
        let left = area.center().x - width / 2.0;
        let painter = ui.painter().clone();
        painter.rect_filled(area, 0.0, BACKGROUND);

        let text = |s: &str, size: f32, color: Color32| {
            painter.layout(
                s.to_string(),
                FontId::proportional(size * unit),
                color,
                width,
            )
        };
        let game = text(&self.screen.game, 20.0, MUTED);
        let headline = text(&self.screen.headline, 40.0, TEXT);
        let detail = text(&self.screen.detail, 20.0, MUTED);
        let (bar_height, button_height) = (10.0 * unit, 52.0 * unit);
        let gap = 14.0 * unit;
        let bar_space = if self.screen.busy {
            2.0 * gap + bar_height
        } else {
            0.0
        };
        let height = game.size().y
            + gap
            + headline.size().y
            + gap
            + detail.size().y
            + bar_space
            + 3.0 * gap
            + button_height;

        let mut y = area.center().y - height / 2.0;
        for galley in [game, headline, detail] {
            let h = galley.size().y;
            painter.galley(pos2(left, y), galley, TEXT);
            y += h + gap;
        }
        if self.screen.busy {
            y += gap;
            let track = Rect::from_min_size(pos2(left, y), vec2(width, bar_height));
            self.bar(ui, track);
            y += bar_height;
        }
        y += 2.0 * gap;

        let mut clicked = None;
        let mut x = left;
        let font = FontId::proportional(20.0 * unit);
        for (i, &button) in self.screen.buttons.iter().enumerate() {
            let label = painter.layout_no_wrap(button.label().into(), font.clone(), TEXT);
            let size = vec2(
                (label.size().x + 48.0 * unit).max(150.0 * unit),
                button_height,
            );
            let rect = Rect::from_min_size(pos2(x, y), size);
            let response = ui.interact(rect, ui.scope_id().with(i), Sense::click());
            response.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::Button, true, button.label())
            });
            if response.hovered() && ui.input(|i| i.pointer.delta() != Vec2::ZERO) {
                self.selected = i;
            }
            let selected = i == self.selected;
            let corner = CornerRadius::same((8.0 * unit).min(255.0) as u8);
            painter.rect_filled(rect, corner, if selected { ACCENT } else { TRACK });
            if selected {
                painter.rect_stroke(
                    rect.expand(3.0 * unit),
                    corner,
                    Stroke::new(2.0 * unit, TEXT),
                    StrokeKind::Outside,
                );
            }
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                button.label(),
                font.clone(),
                TEXT,
            );
            if response.clicked() && self.changed.elapsed() >= GUARD {
                clicked = Some(button);
            }
            x += size.x + 18.0 * unit;
        }
        clicked
    }

    fn bar(&self, ui: &egui::Ui, track: Rect) {
        let corner = CornerRadius::same((track.height() / 2.0).min(255.0) as u8);
        ui.painter().rect_filled(track, corner, TRACK);
        let fill = match self.screen.progress {
            Some(p) => {
                let w = track.width() * (p.clamp(0.0, 1.0) as f32);
                Rect::from_min_size(track.min, vec2(w.max(track.height()), track.height()))
            }
            None => {
                let t = (ui.input(|i| i.time) * 0.45).fract() as f32;
                let w = track.width() * 0.3;
                let x = track.left() - w + t * (track.width() + w);
                Rect::from_min_size(pos2(x, track.top()), vec2(w, track.height())).intersect(track)
            }
        };
        ui.painter().rect_filled(fill, corner, ACCENT);
        if self.screen.progress.is_none() {
            ui.ctx().request_repaint_after(Duration::from_millis(33));
        }
    }
}

impl eframe::App for Window {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        while let Ok(message) = self.screens.try_recv() {
            match message {
                Some(screen) => self.set(screen),
                None => std::process::exit(0),
            }
        }
        let chosen = self.input(&ctx);
        let clicked = self.draw(ui);
        // Closing the window means whatever the last button means.
        let closed = ctx
            .input(|i| i.viewport().close_requested())
            .then(|| self.screen.buttons.last().copied())
            .flatten();
        if let Some(button) = clicked.or(chosen).or(closed) {
            // Windows only lets the program in front hand that place on: let the launcher put
            // Battle.net there.
            #[cfg(windows)]
            unsafe {
                use windows_sys::Win32::UI::WindowsAndMessaging::{
                    ASFW_ANY, AllowSetForegroundWindow,
                };
                AllowSetForegroundWindow(ASFW_ANY);
            }
            reply(&Reply::Pressed(button));
            std::process::exit(0);
        }
        if !self.ready {
            self.ready = true;
            reply(&Reply::Ready);
        }
        if crate::setup::in_game_mode() {
            self.in_front.keep(&ctx);
        }
    }
}

/// Game Mode shows one window at a time, normally the one that opened last. Battle.net's windows
/// open after this one, so when one of them takes over, this one reopens to come back to the
/// front. "Show Battle.net" closes this window for good, so it never gets in the way of that.
#[derive(Default)]
struct Front {
    was_focused: bool,
    last: Option<Instant>,
    times: u32,
}

impl Front {
    fn keep(&mut self, ctx: &egui::Context) {
        let focused = ctx.input(|i| i.focused);
        let rested = self
            .last
            .is_none_or(|t| t.elapsed() > Duration::from_secs(2));
        if focused {
            self.was_focused = true;
        } else if self.was_focused && rested && self.times < 15 {
            self.last = Some(Instant::now());
            self.times += 1;
            // Hiding a window ends its full screen, so that has to be asked for again.
            for command in [
                egui::ViewportCommand::Fullscreen(false),
                egui::ViewportCommand::Visible(false),
                egui::ViewportCommand::Visible(true),
                egui::ViewportCommand::Fullscreen(true),
                egui::ViewportCommand::Focus,
            ] {
                ctx.send_viewport_cmd(command);
            }
        }
        ctx.request_repaint_after(Duration::from_millis(500));
    }
}

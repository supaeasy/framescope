//! A/B-Vergleich: ein zweites Video (B) läuft im selben Fenster auf der Uhr von Video A.

use crate::decoder::Frame;
use crate::player::Player;
use eframe::egui::{self, Color32, Rect};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Schieber über dem Bild: links A, rechts B.
    Wipe,
    SideBySide,
    /// B wird über A eingeblendet (Schieber = Deckkraft von B).
    Blend,
}

impl Mode {
    pub fn next(self) -> Self {
        match self {
            Self::Wipe => Self::SideBySide,
            Self::SideBySide => Self::Blend,
            Self::Blend => Self::Wipe,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Wipe => "Schieber",
            Self::SideBySide => "Nebeneinander",
            Self::Blend => "Überblenden",
        }
    }
}

pub struct Compare {
    pub player: Player,
    pub texture: Option<egui::TextureHandle>,
    pub uploaded: Option<Arc<Frame>>,
    pub mode: Mode,
    /// Position des Schiebers (0..=1): Wipe = Trennlinie, Blend = Deckkraft von B.
    pub split: f32,
    /// Zuletzt an B weitergegebener Stand von A: Ereigniszähler und „spielt“ (`None` = noch nichts).
    /// Ein angekündigter Sync-Start ändert nur „spielt“, nicht den Zähler.
    seen: Option<(u64, bool)>,
    /// B folgt A (sonst laufen beide unabhängig, z. B. um B an eine Stelle zu spulen).
    pub linked: bool,
    /// Versatz in Sekunden: B steht auf `A + offset` (gesetzt beim erneuten Koppeln).
    pub offset: f64,
    /// Bei gelöster Kopplung steuern Tasten und Timeline Video B statt A.
    pub active_b: bool,
    /// Ton von B stumm (Standard: nur der Ton von A ist zu hören).
    pub muted: bool,
}

impl Compare {
    pub fn new(player: Player) -> Self {
        Self {
            player,
            texture: None,
            uploaded: None,
            mode: Mode::Wipe,
            split: 0.5,
            seen: None,
            linked: true,
            offset: 0.0,
            active_b: false,
            muted: true,
        }
    }

    /// Erzwingt eine neue Ausrichtung an A (z. B. nach Öffnen eines anderen Videos A).
    pub fn invalidate(&mut self) {
        self.seen = None;
    }

    /// B an A ausrichten: bei jeder Aktion von A hart, dazwischen läuft B auf der Uhr von A.
    pub fn follow_master(&mut self, a: &Player) {
        if !self.linked {
            self.player.external_clock = None;
            return;
        }
        // In der Pause zählt der angezeigte Frame von A (die Uhr kann zwischen zwei Frames stehen).
        let base = match (&a.current, a.playing) {
            (Some(f), false) => f.pts,
            _ => a.position(),
        };
        let t = base + self.offset;
        if a.playing && !self.player.playing {
            // Vor dem Start setzen, damit der Ton von B gleich nach dieser Uhr startet.
            self.player.external_clock = Some(t);
        }
        let state = Some((a.events, a.playing));
        if state != self.seen && self.player.mirror(t, a.playing) {
            self.seen = state;
        }
        self.player.external_clock = a.playing.then_some(t);
    }

    /// Kopplung lösen: A und B laufen unabhängig; Tasten und Timeline steuern zunächst B.
    pub fn unlink(&mut self) {
        self.linked = false;
        self.active_b = true;
    }

    /// Wieder koppeln: der aktuelle Abstand der angezeigten Frames wird zum Versatz.
    pub fn link(&mut self, a: &Player) {
        let pos = |p: &Player| p.current.as_ref().map_or(p.position(), |f| f.pts);
        let offset = pos(&self.player) - pos(a);
        self.reset_offset();
        self.offset = offset;
    }

    /// Versatz verwerfen und wieder synchron ab gleicher Zeit koppeln.
    pub fn reset_offset(&mut self) {
        self.offset = 0.0;
        self.linked = true;
        // Ein eigener Loop würde B ständig von der Uhr von A wegreißen.
        self.player.loop_on = false;
        self.active_b = false;
        self.invalidate();
    }

    /// Kurztext für Versatz und Kopplung, z. B. „Versatz +1,240 s“.
    pub fn offset_label(&self) -> String {
        if !self.linked {
            return format!(
                "Getrennt · steuert {}",
                if self.active_b { "B" } else { "A" }
            );
        }
        if self.offset.abs() < 0.0005 {
            "Gekoppelt".into()
        } else {
            format!("Versatz {:+.3} s", self.offset).replace('.', ",")
        }
    }
}

/// Größtes Rechteck mit dem Seitenverhältnis von `size`, zentriert in `area`.
pub fn fit(area: Rect, size: egui::Vec2) -> Rect {
    let scale = (area.width() / size.x).min(area.height() / size.y);
    Rect::from_center_size(area.center(), size * scale)
}

/// Teil von `rect` rechts der Linie `x` samt passendem UV-Ausschnitt (für den Schieber).
pub fn right_part(rect: Rect, x: f32) -> Option<(Rect, Rect)> {
    let x = x.clamp(rect.left(), rect.right());
    if rect.right() - x < 0.5 {
        return None;
    }
    let frac = (x - rect.left()) / rect.width();
    let part = Rect::from_min_max(egui::pos2(x, rect.top()), rect.max);
    let uv = Rect::from_min_max(egui::pos2(frac, 0.0), egui::pos2(1.0, 1.0));
    Some((part, uv))
}

pub const FULL_UV: Rect = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));

pub fn fade(alpha: f32) -> Color32 {
    Color32::from_white_alpha((alpha.clamp(0.0, 1.0) * 255.0).round() as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::tests::open;

    #[test]
    fn fit_keeps_aspect_and_centers() {
        let area = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 500.0));
        let r = fit(area, egui::vec2(1920.0, 1080.0));
        assert!((r.height() - 500.0).abs() < 1e-3);
        assert!((r.width() - 888.888).abs() < 0.01);
        assert!((r.center().x - 500.0).abs() < 1e-3);
    }

    #[test]
    fn right_part_maps_uv() {
        let rect = Rect::from_min_size(egui::pos2(100.0, 0.0), egui::vec2(200.0, 100.0));
        let (part, uv) = right_part(rect, 150.0).expect("sichtbar");
        assert_eq!(part.left(), 150.0);
        assert_eq!(part.right(), 300.0);
        assert!((uv.left() - 0.25).abs() < 1e-6);
        assert!(right_part(rect, 300.0).is_none());
        // Links außerhalb: ganzes Bild.
        let (all, uv) = right_part(rect, 0.0).expect("sichtbar");
        assert_eq!(all, rect);
        assert_eq!(uv.left(), 0.0);
    }

    #[test]
    fn mode_cycles() {
        assert_eq!(Mode::Wipe.next().next().next(), Mode::Wipe);
    }

    fn run(a: &mut Player, c: &mut Compare, ms: u64) {
        let t = std::time::Instant::now();
        while t.elapsed().as_millis() < u128::from(ms) {
            a.poll();
            c.player.poll();
            c.follow_master(a);
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
    }

    /// Abstand der angezeigten Frames von A und B.
    fn gap(a: &Player, c: &Compare) -> usize {
        a.frame_no().unwrap().abs_diff(c.player.frame_no().unwrap())
    }

    /// Angekündigter Sync-Start: B muss mit A loslaufen, obwohl sich nur „spielt“ ändert.
    #[test]
    fn b_follows_announced_start() {
        let mut a = open("cut.mp4");
        let mut c = Compare::new(open("cut.mp4"));
        run(&mut a, &mut c, 300);
        a.play_delay = Some(std::time::Duration::from_millis(100));
        a.toggle();
        run(&mut a, &mut c, 1000);
        assert!(a.playing && c.player.playing);
        assert!(a.frame_no() > Some(5) && gap(&a, &c) <= 3);
    }

    /// Ein Loop, der bei gelöster Kopplung auf B gesetzt wurde, darf nach dem Koppeln nicht stören.
    #[test]
    fn relinking_drops_loop_of_b() {
        let mut a = open("cut.mp4");
        let mut c = Compare::new(open("cut.mp4"));
        run(&mut a, &mut c, 300);
        c.unlink();
        (c.player.loop_in, c.player.loop_out) = (Some(0), Some(5));
        c.player.loop_on = true;
        c.link(&a);
        a.toggle();
        run(&mut a, &mut c, 1000);
        assert!(a.frame_no() > Some(10) && gap(&a, &c) <= 3);
    }
}

//! Frame pixels to global points, and a parsed line to the OS-neutral events
//! an input backend posts. Dry-run reports these as `observed.planned`.

use std::fmt;

use crate::lines::{Button, Line};

/// How the pixels of one frame map to global points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mapping {
    /// Area the frame shows, `[x, y, w, h]` in global points.
    pub region: [f64; 4],
    /// `[width, height]` of the frame in pixels.
    pub frame: [u32; 2],
}

impl Mapping {
    pub fn to_global(&self, px: i64, py: i64) -> Result<(f64, f64), String> {
        let [w, h] = self.frame;
        if px < 0 || py < 0 || px >= w as i64 || py >= h as i64 {
            return Err("bad_command: point outside the frame".into());
        }
        Ok(self.pixel(px as f64, py as f64))
    }

    /// Screenshot pixel to global points. A pixel past the frame is clamped
    /// onto the last pixel, so ink at the edge still has a place to land.
    pub fn pixel(&self, x: f64, y: f64) -> (f64, f64) {
        let (sx, sy) = self.scale();
        let max_x = (self.frame[0] as f64 - 1.0).max(0.0);
        let max_y = (self.frame[1] as f64 - 1.0).max(0.0);
        (self.region[0] + (x.clamp(0.0, max_x) + 0.5) * sx, self.region[1] + (y.clamp(0.0, max_y) + 0.5) * sy)
    }

    /// Screenshot pixels per axis, as a length in global points.
    pub fn scale(&self) -> (f64, f64) {
        let w = self.frame[0] as f64;
        let h = self.frame[1] as f64;
        if w <= 0.0 || h <= 0.0 {
            return (1.0, 1.0);
        }
        (self.region[2] / w, self.region[3] / h)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PlannedEvent {
    MouseMove { x: f64, y: f64 },
    MouseDown { button: Button },
    MouseUp { button: Button },
    Scroll { dx: i64, dy: i64 },
    KeyDown { key: String },
    KeyUp { key: String },
    /// Text typed as Unicode (no clipboard, no layout dependence).
    Unicode { text: String },
    Sleep { ms: u64 },
}

impl fmt::Display for PlannedEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = |b: &Button| match b {
            Button::Left => "left",
            Button::Right => "right",
            Button::Middle => "middle",
        };
        match self {
            PlannedEvent::MouseMove { x, y } => write!(f, "mouse_move {x:.1} {y:.1}"),
            PlannedEvent::MouseDown { button } => write!(f, "mouse_down {}", b(button)),
            PlannedEvent::MouseUp { button } => write!(f, "mouse_up {}", b(button)),
            PlannedEvent::Scroll { dx, dy } => write!(f, "scroll {dx} {dy}"),
            PlannedEvent::KeyDown { key } => write!(f, "key_down {key}"),
            PlannedEvent::KeyUp { key } => write!(f, "key_up {key}"),
            PlannedEvent::Unicode { text } => write!(f, "unicode {} chars", text.chars().count()),
            PlannedEvent::Sleep { ms } => write!(f, "sleep {ms}"),
        }
    }
}

/// Screenshot pixels in one wheel notch. Same value as the Python and Swift planners.
const SCROLL_PX_PER_LINE: f64 = 40.0;

/// Pixel delta to wheel notches. Positive pixels become negative notches:
/// positive `dy` scrolls down, and a positive notch scrolls up.
fn scroll_lines(delta: i64) -> i64 {
    if delta == 0 {
        return 0;
    }
    let lines = -round_half_even(delta as f64 / SCROLL_PX_PER_LINE);
    if lines == 0 { if delta > 0 { -1 } else { 1 } } else { lines }
}

/// Python `round` and Swift `.rounded()`: halves go to the even integer.
fn round_half_even(x: f64) -> i64 {
    let floor = x.floor();
    let diff = x - floor;
    let base = floor as i64;
    if diff > 0.5 {
        base + 1
    } else if diff < 0.5 {
        base
    } else if base % 2 == 0 {
        base
    } else {
        base + 1
    }
}

fn mouse_button(key: &str) -> Option<Button> {
    match key {
        "mouse" | "mouse:left" => Some(Button::Left),
        "mouse:right" => Some(Button::Right),
        "mouse:middle" => Some(Button::Middle),
        _ => None,
    }
}

/// Eight steps between the endpoints, matching Python `plan_events`. A single
/// jump is not recognized as a drag by some windows.
fn drag(map: &Mapping, x1: i64, y1: i64, x2: i64, y2: i64) -> Result<Vec<PlannedEvent>, String> {
    use PlannedEvent::*;
    let (x1, y1) = map.to_global(x1, y1)?;
    let (x2, y2) = map.to_global(x2, y2)?;
    let mut evs = vec![MouseMove { x: x1, y: y1 }, MouseDown { button: Button::Left }, Sleep { ms: 50 }];
    for i in 1..=8 {
        let t = f64::from(i) / 8.0;
        evs.push(MouseMove { x: x1 + (x2 - x1) * t, y: y1 + (y2 - y1) * t });
        evs.push(Sleep { ms: 12 });
    }
    evs.push(MouseUp { button: Button::Left });
    Ok(evs)
}

/// Events for a pixel line. Element lines go through accessibility instead.
pub fn plan(line: &Line, map: &Mapping) -> Result<Vec<PlannedEvent>, String> {
    use PlannedEvent::*;
    let at = |x, y| map.to_global(x, y).map(|(x, y)| MouseMove { x, y });
    let click = |button: Button, n: u32| (0..n).flat_map(move |_| [MouseDown { button }, MouseUp { button }]);
    Ok(match line {
        Line::Move { x, y } => vec![at(*x, *y)?],
        Line::Click { x, y, button, count } => std::iter::once(at(*x, *y)?).chain(click(*button, *count)).collect(),
        Line::Double { x, y } => std::iter::once(at(*x, *y)?).chain(click(Button::Left, 2)).collect(),
        Line::Drag { x1, y1, x2, y2 } => drag(map, *x1, *y1, *x2, *y2)?,
        // `dx`/`dy` on the line are screenshot pixels (positive dy scrolls
        // down). PlannedEvent stores wheel notches: positive dy is up,
        // positive dx is left, one notch per 40 screenshot pixels.
        Line::Scroll { x, y, dx, dy } => vec![at(*x, *y)?, Scroll { dx: scroll_lines(*dx), dy: scroll_lines(*dy) }],
        Line::Type { text } => vec![Unicode { text: text.clone() }],
        Line::Press { keys } => keys
            .iter()
            .map(|k| KeyDown { key: k.clone() })
            .chain(keys.iter().rev().map(|k| KeyUp { key: k.clone() }))
            .collect(),
        Line::Hold { key } => match mouse_button(key) {
            Some(button) => vec![MouseDown { button }],
            None => vec![KeyDown { key: key.clone() }],
        },
        // `release all` stays a single key-up named `all`. The input backend
        // expands it into whatever that backend is still holding.
        Line::Release { key } => match mouse_button(key) {
            Some(button) => vec![MouseUp { button }],
            None => vec![KeyUp { key: key.clone() }],
        },
        Line::Wait { ms } => vec![Sleep { ms: *ms }],
        Line::PressElement { .. }
        | Line::TypeElement { .. }
        | Line::FocusElement { .. }
        | Line::NoInput { .. }
        | Line::Open { .. }
        | Line::Ink { .. } => vec![],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lines::{parse, Button};

    const MAP: Mapping = Mapping { region: [100.0, 50.0, 640.0, 400.0], frame: [1280, 800] };

    #[test]
    fn maps_frame_pixels_into_the_region() {
        assert_eq!(MAP.to_global(0, 0).unwrap(), (100.25, 50.25));
        assert_eq!(MAP.to_global(1279, 799).unwrap(), (739.75, 449.75));
        assert!(MAP.to_global(1280, 0).is_err());
        assert!(MAP.to_global(-1, 0).is_err());
    }

    #[test]
    fn plans_clicks_combos_and_text() {
        let click = plan(&parse("click 640 360").unwrap(), &MAP).unwrap();
        assert_eq!(click.iter().map(ToString::to_string).collect::<Vec<_>>(),
                   ["mouse_move 420.2 230.2", "mouse_down left", "mouse_up left"]);
        let combo = plan(&parse("press cmd+shift+t").unwrap(), &MAP).unwrap();
        assert_eq!(combo.iter().map(ToString::to_string).collect::<Vec<_>>(),
                   ["key_down cmd", "key_down shift", "key_down t", "key_up t", "key_up shift", "key_up cmd"]);
        // The plan never carries typed text into logs, only its length.
        let typed = plan(&parse(r#"type "secret words""#).unwrap(), &MAP).unwrap();
        assert_eq!(typed[0].to_string(), "unicode 12 chars");
        assert!(plan(&parse("click 5000 5").unwrap(), &MAP).is_err());
        let hold = plan(&parse("hold mouse right").unwrap(), &MAP).unwrap();
        assert!(matches!(hold[0], PlannedEvent::MouseDown { button: Button::Right }));
        let release = plan(&parse("release mouse").unwrap(), &MAP).unwrap();
        assert!(matches!(release[0], PlannedEvent::MouseUp { button: Button::Left }));
        let dragged = plan(&parse("drag 0 0 80 40").unwrap(), &MAP).unwrap();
        let moves = dragged.iter().filter(|e| matches!(e, PlannedEvent::MouseMove { .. })).count();
        assert_eq!(moves, 9); // start, then eight steps
        assert!(matches!(dragged[1], PlannedEvent::MouseDown { button: Button::Left }));
        assert!(matches!(dragged.last(), Some(PlannedEvent::MouseUp { button: Button::Left })));
    }

    #[test]
    fn scroll_pixels_become_wheel_notches() {
        // 400 screenshot pixels down is 10 notches, and the wheel sign is up-positive.
        let down = plan(&parse("scroll 10 10 0 400").unwrap(), &MAP).unwrap();
        assert!(matches!(down[1], PlannedEvent::Scroll { dx: 0, dy: -10 }));
        // A short nudge still moves one notch. 100/40 is 2.5, which rounds half to even (2).
        let nudge = plan(&parse("scroll 10 10 0 -5").unwrap(), &MAP).unwrap();
        assert!(matches!(nudge[1], PlannedEvent::Scroll { dx: 0, dy: 1 }));
        let half = plan(&parse("scroll 10 10 0 100").unwrap(), &MAP).unwrap();
        assert!(matches!(half[1], PlannedEvent::Scroll { dx: 0, dy: -2 }));
        // Positive dx is content to the right, which is a negative (rightward) wheel dx.
        let right = plan(&parse("scroll 10 10 80 0").unwrap(), &MAP).unwrap();
        assert!(matches!(right[1], PlannedEvent::Scroll { dx: -2, dy: 0 }));
        // "scroll down" is 3 notches of 120 screenshot pixels.
        let spoken = plan(&parse("scroll 10 10 0 360").unwrap(), &MAP).unwrap();
        assert!(matches!(spoken[1], PlannedEvent::Scroll { dx: 0, dy: -9 }));
    }

    #[test]
    fn pixel_matches_to_global_inside_the_frame() {
        assert_eq!(MAP.pixel(0.0, 0.0), MAP.to_global(0, 0).unwrap());
        assert_eq!(MAP.pixel(1279.0, 799.0), MAP.to_global(1279, 799).unwrap());
        assert_eq!(MAP.pixel(-5.0, 0.0), MAP.to_global(0, 0).unwrap());
        assert_eq!(MAP.scale(), (0.5, 0.5));
    }
}

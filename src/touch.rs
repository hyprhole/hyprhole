//! Virtual multi-touch screen (uinput) bound to the phone monitor, so desktop apps
//! get real touch: their own scrolling, pinch-zoom, selection handles and long-press
//! menus, instead of a mouse pretending to be a finger.

use evdev::uinput::VirtualDevice;
use evdev::{AbsInfo, AbsoluteAxisCode as Abs, AttributeSet, EventType, InputEvent, KeyCode, PropType, UinputAbsSetup};
use std::sync::Mutex;

/// Device name as Hyprland reports it (`hyprctl devices`), used in `hl.device{}`.
pub const DEVICE_NAME: &str = "hyprhole-touch";
const SLOTS: usize = 10;
const MAX: i32 = 65535;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Down,
    Move,
    Up,
}

/// Multi-touch protocol B state: which phone finger id holds which slot.
#[derive(Default)]
struct Slots {
    ids: [Option<u32>; SLOTS],
    next_tracking: i32,
}

impl Slots {
    /// Kernel events for one finger change (without the closing SYN_REPORT).
    fn events(&mut self, id: u32, phase: Phase, x: f64, y: f64) -> Vec<(u16, u16, i32)> {
        let abs = EventType::ABSOLUTE.0;
        let slot = match self.ids.iter().position(|s| *s == Some(id)) {
            Some(s) => s,
            None if phase == Phase::Down => match self.ids.iter().position(Option::is_none) {
                Some(s) => s,
                None => return vec![],
            },
            None => return vec![],
        };
        let px = (x.clamp(0.0, 1.0) * MAX as f64).round() as i32;
        let py = (y.clamp(0.0, 1.0) * MAX as f64).round() as i32;
        let mut ev = vec![(abs, Abs::ABS_MT_SLOT.0, slot as i32)];
        match phase {
            Phase::Down => {
                if self.ids[slot].is_none() {
                    self.ids[slot] = Some(id);
                    self.next_tracking = (self.next_tracking + 1) & 0xffff;
                    ev.push((abs, Abs::ABS_MT_TRACKING_ID.0, self.next_tracking));
                }
                ev.extend([(abs, Abs::ABS_MT_POSITION_X.0, px), (abs, Abs::ABS_MT_POSITION_Y.0, py)]);
            }
            Phase::Move => ev.extend([(abs, Abs::ABS_MT_POSITION_X.0, px), (abs, Abs::ABS_MT_POSITION_Y.0, py)]),
            Phase::Up => {
                self.ids[slot] = None;
                ev.push((abs, Abs::ABS_MT_TRACKING_ID.0, -1));
            }
        }
        // Single-touch emulation for clients that only read BTN_TOUCH/ABS_X/ABS_Y.
        let any = self.ids.iter().any(Option::is_some);
        ev.push((EventType::KEY.0, KeyCode::BTN_TOUCH.0, any as i32));
        if phase != Phase::Up {
            ev.extend([(abs, Abs::ABS_X.0, px), (abs, Abs::ABS_Y.0, py)]);
        }
        ev
    }

    fn release_all(&mut self) -> Vec<(u16, u16, i32)> {
        let held: Vec<u32> = self.ids.iter().flatten().copied().collect();
        held.into_iter().flat_map(|id| self.events(id, Phase::Up, 0.0, 0.0)).collect()
    }
}

#[derive(Default)]
pub struct Touch {
    inner: Mutex<Option<(VirtualDevice, Slots)>>,
}

impl Touch {
    /// Create the device (idempotent). Hyprland maps it to the phone monitor through
    /// the `hl.device` rule the phone monitor setup installs.
    pub fn start(&self) {
        let mut g = self.inner.lock().unwrap();
        if g.is_some() {
            return;
        }
        match create() {
            Ok(dev) => {
                *g = Some((dev, Slots::default()));
                tracing::info!("virtual touchscreen {DEVICE_NAME} created");
            }
            Err(e) => tracing::warn!("virtual touchscreen unavailable ({e}); touch falls back to pointer"),
        }
    }

    pub fn stop(&self) {
        self.cancel();
        self.inner.lock().unwrap().take();
    }

    pub fn available(&self) -> bool {
        self.inner.lock().unwrap().is_some()
    }

    pub fn finger(&self, id: u32, phase: Phase, x: f64, y: f64) {
        let mut g = self.inner.lock().unwrap();
        let Some((dev, slots)) = g.as_mut() else { return };
        let ev = slots.events(id, phase, x, y);
        emit(dev, &ev);
    }

    /// Lift every finger (phone took over the gesture, or the session ended).
    pub fn cancel(&self) {
        let mut g = self.inner.lock().unwrap();
        let Some((dev, slots)) = g.as_mut() else { return };
        let ev = slots.release_all();
        emit(dev, &ev);
    }
}

fn emit(dev: &mut VirtualDevice, ev: &[(u16, u16, i32)]) {
    if ev.is_empty() {
        return;
    }
    let ev: Vec<InputEvent> = ev.iter().map(|&(t, c, v)| InputEvent::new(t, c, v)).collect();
    if let Err(e) = dev.emit(&ev) {
        tracing::warn!("touch: {e}");
    }
}

fn create() -> std::io::Result<VirtualDevice> {
    let axis = |code: Abs, max: i32| UinputAbsSetup::new(code, AbsInfo::new(0, 0, max, 0, 0, 0));
    let mut b = VirtualDevice::builder()?
        .name(DEVICE_NAME)
        .with_keys(&AttributeSet::from_iter([KeyCode::BTN_TOUCH]))?
        .with_properties(&AttributeSet::from_iter([PropType::DIRECT]))?;
    for (code, max) in [
        (Abs::ABS_X, MAX),
        (Abs::ABS_Y, MAX),
        (Abs::ABS_MT_SLOT, SLOTS as i32 - 1),
        (Abs::ABS_MT_TRACKING_ID, 0xffff),
        (Abs::ABS_MT_POSITION_X, MAX),
        (Abs::ABS_MT_POSITION_Y, MAX),
    ] {
        b = b.with_absolute_axis(&axis(code, max))?;
    }
    b.build()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codes(ev: &[(u16, u16, i32)]) -> Vec<(u16, i32)> {
        ev.iter().map(|&(_, c, v)| (c, v)).collect()
    }

    #[test]
    fn two_fingers_get_their_own_slots_and_btn_touch_tracks_any() {
        let mut s = Slots::default();
        let a = s.events(7, Phase::Down, 0.0, 1.0);
        assert_eq!(&codes(&a)[..4], [(0x2f, 0), (0x39, 1), (0x35, 0), (0x36, MAX)]);
        let b = s.events(9, Phase::Down, 0.5, 0.5);
        assert_eq!(&codes(&b)[..2], [(0x2f, 1), (0x39, 2)]);
        let up = s.events(7, Phase::Up, 0.0, 0.0);
        assert_eq!(codes(&up), [(0x2f, 0), (0x39, -1), (KeyCode::BTN_TOUCH.0, 1)]);
        let up = s.events(9, Phase::Up, 0.0, 0.0);
        assert_eq!(codes(&up).last(), Some(&(KeyCode::BTN_TOUCH.0, 0)));
    }

    #[test]
    fn unknown_fingers_and_overflow_are_ignored() {
        let mut s = Slots::default();
        assert!(s.events(1, Phase::Move, 0.1, 0.1).is_empty());
        assert!(s.events(1, Phase::Up, 0.1, 0.1).is_empty());
        for id in 0..SLOTS as u32 {
            assert!(!s.events(id, Phase::Down, 0.1, 0.1).is_empty());
        }
        assert!(s.events(99, Phase::Down, 0.1, 0.1).is_empty());
        assert_eq!(s.release_all().iter().filter(|e| e.1 == 0x39 && e.2 == -1).count(), SLOTS);
        assert!(s.ids.iter().all(Option::is_none));
    }
}

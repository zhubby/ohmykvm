//! In-memory USB reports. Only aggregate counts are exposed to the console.
use serde_json::{Value, json};

#[derive(Clone, Default)]
pub struct Hid {
    // Boot keyboard layout: modifiers, reserved byte, six simultaneous keys.
    keyboard: [u8; 8],
    // Relative mouse layout: buttons, X, Y, vertical wheel.
    mouse: [u8; 4],
    reports: u64,
}

impl Hid {
    pub fn apply(&mut self, kind: &str, payload: &Value) -> Result<(), &'static str> {
        let fields = payload.as_object().ok_or("invalid_payload")?;
        match kind {
            "key_down" | "key_up" if fields.len() == 1 => {
                let usage = payload["usage"].as_u64().ok_or("invalid_usage")?;
                self.key(usage, kind == "key_down")?;
                self.mouse = [self.mouse[0], 0, 0, 0];
            }
            "mouse_move" if fields.len() == 2 => {
                let dx = relative(&payload["dx"])?;
                let dy = relative(&payload["dy"])?;
                self.mouse = [self.mouse[0], dx, dy, 0];
            }
            "mouse_button" if fields.len() == 2 => {
                // DOM button order is left, middle, right. HID uses left, right, middle.
                let mask = match payload["button"].as_u64() {
                    Some(0) => 1,
                    Some(1) => 4,
                    Some(2) => 2,
                    _ => return Err("invalid_button"),
                };
                let down = payload["down"].as_bool().ok_or("invalid_button")?;
                let buttons = set_bit(self.mouse[0], mask, down);
                self.mouse = [buttons, 0, 0, 0];
            }
            "mouse_wheel" if fields.len() == 1 => {
                let delta = relative(&payload["delta"])?;
                if delta == 0 {
                    return Err("invalid_delta");
                }
                self.mouse = [self.mouse[0], 0, 0, delta];
            }
            "release_all" if fields.is_empty() => {
                self.release_all();
                return Ok(());
            }
            _ => return Err("invalid_input"),
        }
        self.reports = self.reports.saturating_add(1);
        Ok(())
    }

    fn key(&mut self, usage: u64, down: bool) -> Result<(), &'static str> {
        match usage {
            0xe0..=0xe7 => {
                self.keyboard[0] = set_bit(self.keyboard[0], 1 << (usage - 0xe0), down);
            }
            // Exclude keyboard error codes, reserved usages and non-keyboard pages.
            0x04..=0xa4 | 0xb0..=0xdd => {
                let usage = usage as u8;
                let keys = &mut self.keyboard[2..];
                if down {
                    if !keys.contains(&usage) {
                        let slot = keys
                            .iter_mut()
                            .find(|key| **key == 0)
                            .ok_or("key_rollover")?;
                        *slot = usage;
                    }
                } else if let Some(slot) = keys.iter_mut().find(|key| **key == usage) {
                    *slot = 0;
                }
            }
            _ => return Err("invalid_usage"),
        }
        Ok(())
    }

    pub fn release_all(&mut self) {
        self.keyboard = [0; 8];
        self.mouse = [0; 4];
        self.reports = self.reports.saturating_add(2);
    }

    pub fn report(&self) -> kvm_agent::HidReport {
        kvm_agent::HidReport {
            keyboard: self.keyboard,
            mouse: self.mouse,
        }
    }

    pub fn summary(&self) -> Value {
        let keys = self.keyboard[2..].iter().filter(|key| **key != 0).count();
        json!({
            "keys_down": keys + self.keyboard[0].count_ones() as usize,
            "buttons_down": self.mouse[0].count_ones(),
            "reports": self.reports,
        })
    }
}

fn set_bit(bits: u8, mask: u8, down: bool) -> u8 {
    if down { bits | mask } else { bits & !mask }
}

fn relative(value: &Value) -> Result<u8, &'static str> {
    match value.as_i64() {
        Some(delta @ -127..=127) => Ok(delta as i8 as u8),
        _ => Err("invalid_delta"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifiers_and_duplicate_presses_do_not_consume_key_slots() {
        let mut hid = Hid::default();
        for usage in [0xe0, 0xe7, 4, 4, 5, 6, 7, 8, 9] {
            hid.apply("key_down", &json!({"usage": usage})).unwrap();
        }
        assert_eq!(hid.keyboard, [0x81, 0, 4, 5, 6, 7, 8, 9]);
        assert_eq!(
            hid.apply("key_down", &json!({"usage": 10})),
            Err("key_rollover")
        );
        assert_eq!(
            hid.summary(),
            json!({"keys_down":8,"buttons_down":0,"reports":9})
        );
        hid.apply("key_up", &json!({"usage": 0xe0})).unwrap();
        hid.apply("key_up", &json!({"usage": 6})).unwrap();
        hid.apply("key_down", &json!({"usage": 10})).unwrap();
        assert_eq!(hid.keyboard, [0x80, 0, 4, 5, 10, 7, 8, 9]);
    }

    #[test]
    fn drag_carries_buttons_but_never_replays_motion_or_wheel() {
        let mut hid = Hid::default();
        for (button, mask) in [(0, 1), (1, 5), (2, 7)] {
            hid.apply("mouse_button", &json!({"button":button,"down":true}))
                .unwrap();
            assert_eq!(hid.mouse, [mask, 0, 0, 0]);
        }
        hid.apply("mouse_move", &json!({"dx":-127,"dy":127}))
            .unwrap();
        assert_eq!(hid.mouse, [7, 129, 127, 0]);
        hid.apply("mouse_wheel", &json!({"delta":-1})).unwrap();
        assert_eq!(hid.mouse, [7, 0, 0, 255]);
        hid.apply("mouse_button", &json!({"button":1,"down":false}))
            .unwrap();
        assert_eq!(hid.mouse, [3, 0, 0, 0]);
        assert_eq!(hid.summary()["buttons_down"], 2);
    }

    #[test]
    fn release_all_emits_two_neutral_reports_each_time() {
        let mut hid = Hid::default();
        hid.apply("key_down", &json!({"usage":0xe1})).unwrap();
        hid.apply("key_down", &json!({"usage":42})).unwrap();
        hid.apply("mouse_button", &json!({"button":2,"down":true}))
            .unwrap();
        hid.apply("release_all", &json!({})).unwrap();
        assert_eq!(hid.keyboard, [0; 8]);
        assert_eq!(hid.mouse, [0; 4]);
        assert_eq!(
            hid.summary(),
            json!({"keys_down":0,"buttons_down":0,"reports":5})
        );
        hid.release_all();
        assert_eq!(hid.reports, 7);
    }

    #[test]
    fn malformed_events_leave_both_reports_unchanged() {
        let mut hid = Hid::default();
        hid.apply("key_down", &json!({"usage":4})).unwrap();
        hid.apply("mouse_move", &json!({"dx":3,"dy":-4})).unwrap();
        let before = (hid.keyboard, hid.mouse, hid.reports);
        for (kind, payload) in [
            ("key_down", json!({"usage":3})),
            ("key_down", json!({"usage":-1})),
            ("key_down", json!({"usage":0xa5})),
            ("key_up", json!({"usage":260})),
            ("mouse_button", json!({"button":3,"down":true})),
            ("mouse_button", json!({"button":0,"down":1})),
            ("mouse_move", json!({"dx":6,"dy":-128})),
            ("mouse_move", json!({"dx":128,"dy":1})),
            ("mouse_move", json!({"dx":1})),
            ("mouse_wheel", json!({"delta":0})),
            ("mouse_wheel", json!({"delta":0.5})),
            ("release_all", json!({"unexpected":true})),
            ("release_all", Value::Null),
            ("other", json!({})),
        ] {
            assert!(hid.apply(kind, &payload).is_err());
            assert_eq!((hid.keyboard, hid.mouse, hid.reports), before);
        }
    }
}

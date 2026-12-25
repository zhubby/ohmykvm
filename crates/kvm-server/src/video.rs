//! A small MJPEG simulator used before a real V4L2/UVC capture device is attached.
//!
//! The simulator keeps the capture boundary deliberately small. A caller owns the
//! returned [`watch::Sender`] and creates one receiver per HTTP/WebSocket client with
//! [`watch::Sender::subscribe`]. The worker does not render or encode frames while
//! there are no subscribers, which keeps the development board idle between clients.

use axum::body::Bytes;
use font8x8::UnicodeFonts;
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

/// The simulator follows the target hardware acceptance mode. Hardware mode
/// remains selected by the capture card's negotiated capabilities.
pub const WIDTH: u16 = 1920;
pub const HEIGHT: u16 = 1080;
pub const FPS: u64 = 30;

const DESIGN_WIDTH: u32 = 1280;
const DESIGN_HEIGHT: u32 = 720;

const JPEG_QUALITY: u8 = 82;
const IDLE_POLL: Duration = Duration::from_millis(25);

#[derive(Clone, Debug)]
pub struct Frame {
    pub jpeg: Bytes,
    pub seq: u64,
}

/// Start the simulator and return the channel used to distribute frames.
///
/// The returned sender contains a valid frame immediately, so a newly connected
/// client can subscribe before the first worker tick. The worker owns an internal
/// sender clone. Once the caller drops its sender and all receivers disappear, the
/// worker observes that it is the only sender and exits.
pub fn start() -> watch::Sender<Frame> {
    // The simulator pattern is static. Encoding it once avoids copying a
    // 6.2 MiB RGB buffer and running JPEG compression for every 30 FPS tick.
    // `Bytes::clone` is reference counted, so each published frame is cheap
    // while the sequence remains observable to stream clients.
    let template = encode_frame(0).jpeg;
    let initial = Frame {
        jpeg: template.clone(),
        seq: 0,
    };
    let (sender, initial_receiver) = watch::channel(initial);
    drop(initial_receiver);
    let worker_sender = sender.clone();

    thread::Builder::new()
        .name("ohmykvm-sim-video".to_owned())
        .spawn(move || {
            run_worker(worker_sender, move |seq| Frame {
                jpeg: template.clone(),
                seq,
            })
        })
        .expect("video simulator thread must start");

    sender
}

fn run_worker(sender: watch::Sender<Frame>, mut encode: impl FnMut(u64) -> Frame) {
    // Keep the cadence at the requested rate instead of truncating 1/30 s to
    // 33 ms, which would gradually run the simulator above 30 FPS.
    let interval = Duration::from_nanos(1_000_000_000 / FPS);
    let mut seq = 1u64;

    loop {
        // A watch sender is also the worker's lifetime token. If it is the only
        // sender and no receiver remains, the service has been shut down.
        if sender.receiver_count() == 0 {
            if sender.sender_count() <= 1 {
                break;
            }
            thread::sleep(IDLE_POLL);
            continue;
        }

        let started = Instant::now();
        // The last viewer may have left during encoding. Keep this frame for
        // future viewers and let the next tick decide whether to go idle.
        sender.send_replace(encode(seq));
        seq = seq.wrapping_add(1);
        thread::sleep(interval.saturating_sub(started.elapsed()));
    }
}

fn encode_frame(seq: u64) -> Frame {
    // Static geometry is shared by every frame. Only metadata and the timestamp
    // are painted on a private copy before JPEG encoding.
    let mut rgb = static_background().clone();
    draw_dynamic_overlay(&mut rgb, seq);

    let mut jpeg = Vec::with_capacity(rgb.len() / 8);
    let mut encoder = Encoder::new(&mut jpeg, JPEG_QUALITY);
    encoder.set_sampling_factor(SamplingFactor::F_2_2);
    encoder
        .encode(&rgb, WIDTH, HEIGHT, ColorType::Rgb)
        .expect("simulator image must encode");

    Frame {
        jpeg: Bytes::from(jpeg),
        seq,
    }
}

fn static_background() -> &'static Vec<u8> {
    static BACKGROUND: OnceLock<Vec<u8>> = OnceLock::new();
    BACKGROUND.get_or_init(|| {
        let mut rgb = vec![0u8; WIDTH as usize * HEIGHT as usize * 3];
        draw_static_background(&mut rgb);
        rgb
    })
}

fn draw_static_background(rgb: &mut [u8]) {
    fill(rgb, (7, 12, 18));
    rect(rgb, 34, 34, 1212, 652, (25, 36, 46));
    rect(rgb, 48, 48, 1184, 624, (11, 19, 27));

    // A low-contrast grid makes scaling and dropped-line artifacts obvious while
    // remaining unobtrusive behind a real capture feed.
    for x in (64..=1216).step_by(32) {
        line(rgb, x, 48, x, 671, (16, 31, 39));
    }
    for y in (64..=656).step_by(32) {
        line(rgb, 48, y, 1231, y, (16, 31, 39));
    }

    // Standard seven-colour bars plus a white reference patch.
    let bars = [
        (235, 235, 235),
        (235, 235, 16),
        (16, 235, 235),
        (16, 235, 16),
        (235, 16, 235),
        (235, 16, 16),
        (16, 16, 235),
        (122, 122, 122),
    ];
    for (index, color) in bars.iter().copied().enumerate() {
        rect(rgb, 86 + index as u32 * 136, 86, 132, 50, color);
    }
    rect(rgb, 86, 86, 8, 50, (225, 183, 92));

    // Ten-step grayscale ramp.
    for index in 0..10u32 {
        let level = 24 + index * 23;
        rect(
            rgb,
            86 + index * 48,
            144,
            45,
            20,
            (level as u8, level as u8, level as u8),
        );
    }

    // Centre calibration circle, crosshair, and graduated axes.
    circle(rgb, 640, 362, 194, (42, 75, 84), false);
    circle(rgb, 640, 362, 157, (34, 58, 68), false);
    line(rgb, 640, 148, 640, 576, (57, 102, 111));
    line(rgb, 426, 362, 854, 362, (57, 102, 111));
    circle(rgb, 640, 362, 6, (225, 183, 92), true);
    for index in 0..9u32 {
        let x = 455 + index * 46;
        line(rgb, x, 347, x, 377, (96, 137, 143));
    }
    for index in 0..7u32 {
        let y = 209 + index * 51;
        line(rgb, 625, y, 655, y, (96, 137, 143));
    }

    text(rgb, 92, 224, "OhMyKVM", 5, (231, 239, 236));
    text(
        rgb,
        92,
        276,
        "SIMULATED INPUT  /  UVC BRING-UP",
        2,
        (91, 166, 170),
    );
    text(
        rgb,
        92,
        516,
        "VIDEO PATH  UHC07  >  V4L2  >  MJPEG",
        2,
        (91, 166, 170),
    );

    // A separate lower strip leaves room for both the frame counter and status.
    rect(rgb, 86, 572, 1100, 2, (54, 93, 99));
}

fn draw_dynamic_overlay(rgb: &mut [u8], seq: u64) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        % 86_400;
    let hours = now / 3_600;
    let minutes = (now / 60) % 60;
    let seconds = now % 60;

    text(
        rgb,
        92,
        600,
        &format!(
            "FRAME {:06}   {}x{}   MJPEG   {:02} FPS",
            seq, WIDTH, HEIGHT, FPS
        ),
        2,
        (142, 157, 157),
    );
    text(
        rgb,
        92,
        630,
        &format!("UTC {:02}:{:02}:{:02}", hours, minutes, seconds),
        2,
        (142, 157, 157),
    );
    text(rgb, 872, 630, "NO TARGET ATTACHED", 2, (216, 130, 93));
}

fn fill(rgb: &mut [u8], color: (u8, u8, u8)) {
    for pixel in rgb.as_chunks_mut::<3>().0 {
        pixel.copy_from_slice(&[color.0, color.1, color.2]);
    }
}

fn rect(rgb: &mut [u8], x: u32, y: u32, width: u32, height: u32, color: (u8, u8, u8)) {
    let x_start = design_x(x).min(WIDTH as u32);
    let y_start = design_y(y).min(HEIGHT as u32);
    let x_end = design_x(x.saturating_add(width)).min(WIDTH as u32);
    let y_end = design_y(y.saturating_add(height)).min(HEIGHT as u32);
    for row in y_start..y_end {
        for column in x_start..x_end {
            let offset = ((row * WIDTH as u32 + column) * 3) as usize;
            rgb[offset..offset + 3].copy_from_slice(&[color.0, color.1, color.2]);
        }
    }
}

fn line(rgb: &mut [u8], x0: u32, y0: u32, x1: u32, y1: u32, color: (u8, u8, u8)) {
    let (x0, y0, x1, y1) = (design_x(x0), design_y(y0), design_x(x1), design_y(y1));
    let (mut x, mut y) = (x0 as i32, y0 as i32);
    let dx = (x1 as i32 - x0 as i32).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let dy = -(y1 as i32 - y0 as i32).abs();
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut error = dx + dy;
    loop {
        if x >= 0 && y >= 0 && x < WIDTH as i32 && y < HEIGHT as i32 {
            let offset = ((y as u32 * WIDTH as u32 + x as u32) * 3) as usize;
            rgb[offset..offset + 3].copy_from_slice(&[color.0, color.1, color.2]);
        }
        if x == x1 as i32 && y == y1 as i32 {
            break;
        }
        let twice = error * 2;
        if twice >= dy {
            error += dy;
            x += sx;
        }
        if twice <= dx {
            error += dx;
            y += sy;
        }
    }
}

fn circle(
    rgb: &mut [u8],
    center_x: u32,
    center_y: u32,
    radius: u32,
    color: (u8, u8, u8),
    filled: bool,
) {
    let center_x = design_x(center_x);
    let center_y = design_y(center_y);
    let radius_x = design_x(radius);
    let radius_y = design_y(radius);
    let radius_product = radius_x as i64 * radius_y as i64;
    let radius_squared = radius_product * radius_product;
    let y_end = (center_y + radius_y).min(HEIGHT as u32 - 1);
    let x_end = (center_x + radius_x).min(WIDTH as u32 - 1);
    for y in center_y.saturating_sub(radius_y)..=y_end {
        for x in center_x.saturating_sub(radius_x)..=x_end {
            let dx = (x as i64 - center_x as i64) * radius_y as i64;
            let dy = (y as i64 - center_y as i64) * radius_x as i64;
            let distance = dx * dx + dy * dy;
            if (filled && distance <= radius_squared)
                || (!filled && (distance - radius_squared).abs() < radius_product * 2)
            {
                let offset = ((y * WIDTH as u32 + x) * 3) as usize;
                rgb[offset..offset + 3].copy_from_slice(&[color.0, color.1, color.2]);
            }
        }
    }
}

fn design_x(value: u32) -> u32 {
    value.saturating_mul(WIDTH as u32) / DESIGN_WIDTH
}

fn design_y(value: u32) -> u32 {
    value.saturating_mul(HEIGHT as u32) / DESIGN_HEIGHT
}

fn text(rgb: &mut [u8], x: u32, y: u32, value: &str, scale: u32, color: (u8, u8, u8)) {
    let mut cursor = x;
    for character in value.chars() {
        let Some(glyph) = font8x8::BASIC_FONTS.get(character) else {
            cursor += 8 * scale;
            continue;
        };
        for (row, bits) in glyph.iter().copied().enumerate() {
            for column in 0..8u32 {
                if bits & (1 << column) != 0 {
                    rect(
                        rgb,
                        cursor + column * scale,
                        y + row as u32 * scale,
                        scale,
                        scale,
                        color,
                    );
                }
            }
        }
        cursor += 9 * scale;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_frame_is_a_valid_jpeg_with_expected_dimensions() {
        let frame = encode_frame(7);
        assert_eq!(frame.seq, 7);
        assert!(frame.jpeg.starts_with(&[0xff, 0xd8]));
        assert!(frame.jpeg.ends_with(&[0xff, 0xd9]));
        assert_eq!(jpeg_dimensions(&frame.jpeg), Some((WIDTH, HEIGHT)));
        assert!(frame.jpeg.len() > 8_000);
    }

    #[tokio::test]
    async fn simulator_pauses_without_subscribers() {
        let sender = start();
        let mut receiver = sender.subscribe();
        next_frame(&mut receiver).await;
        drop(receiver);

        // Allow an in-flight tick to finish, then verify that no further encoding
        // happens while the channel has no receivers.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let paused_seq = sender.borrow().seq;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(sender.borrow().seq, paused_seq);
    }

    #[tokio::test]
    async fn last_viewer_leaving_during_encoding_does_not_stop_future_streams() {
        let (sender, receiver) = watch::channel(encode_frame(0));
        let worker_sender = sender.clone();
        let worker = thread::spawn(move || {
            let mut last_viewer = Some(receiver);
            run_worker(worker_sender, |seq| {
                let frame = encode_frame(seq);
                // Disconnect after the worker checked the viewer count, before publication.
                drop(last_viewer.take());
                frame
            });
        });

        tokio::time::timeout(Duration::from_secs(2), async {
            while sender.borrow().seq == 0 {
                tokio::time::sleep(IDLE_POLL).await;
            }
        })
        .await
        .expect("the in-flight frame should be published even without a viewer");

        for _ in 0..3 {
            let mut viewer = sender.subscribe();
            next_frame(&mut viewer).await;
            next_frame(&mut viewer).await;
        }
        drop(sender);
        worker.join().unwrap();
    }

    async fn next_frame(viewer: &mut watch::Receiver<Frame>) {
        let previous = viewer.borrow_and_update().seq;
        tokio::time::timeout(Duration::from_secs(2), viewer.changed())
            .await
            .expect("video stalled")
            .expect("video channel closed");
        assert!(viewer.borrow().seq > previous);
    }

    fn jpeg_dimensions(jpeg: &[u8]) -> Option<(u16, u16)> {
        if jpeg.len() < 4 || jpeg[0..2] != [0xff, 0xd8] {
            return None;
        }
        let mut index = 2;
        while index + 3 < jpeg.len() {
            if jpeg[index] != 0xff {
                index += 1;
                continue;
            }
            while index < jpeg.len() && jpeg[index] == 0xff {
                index += 1;
            }
            if index >= jpeg.len() {
                return None;
            }
            let marker = jpeg[index];
            index += 1;
            if marker == 0xd9 || marker == 0xda {
                return None;
            }
            if index + 1 >= jpeg.len() {
                return None;
            }
            let length = u16::from_be_bytes([jpeg[index], jpeg[index + 1]]) as usize;
            if length < 2 || index + length > jpeg.len() {
                return None;
            }
            let is_start_of_frame = matches!(
                marker,
                0xc0..=0xc3
                    | 0xc5..=0xc7
                    | 0xc9..=0xcb
                    | 0xcd..=0xcf
            );
            if is_start_of_frame && length >= 7 {
                let height = u16::from_be_bytes([jpeg[index + 3], jpeg[index + 4]]);
                let width = u16::from_be_bytes([jpeg[index + 5], jpeg[index + 6]]);
                return Some((width, height));
            }
            index += length;
        }
        None
    }
}

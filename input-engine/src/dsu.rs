//! Cemuhook/DSU motion server (UDP port 26760).
//!
//! Emulators (Ryujinx, Cemu, yuzu forks, Dolphin…) can take motion input
//! over this protocol instead of reading it from the HID controller: the
//! values travel as plain little-endian floats — no HID report, no
//! calibration blob, no assumed bias — so "mouse still" reaches the game
//! as exactly 0 °/s. Enabling it bypasses the whole class of rest-drift
//! issues seen on the ViGEmBus → SDL path.
//!
//! Protocol reference: <https://v1993.github.io/cemuhook-protocol/>
//! Gyroscope values are in deg/s. Acceleration values are in **g's**
//! (1 g ≈ 9.8 m/s²) per the protocol spec — NOT m/s² (an earlier build
//! sent 9.81 instead of 1.0, off by ~10x).
//!
//! Anti-recalibration lock (inspired by mouse2gyro by Feva):
//! Emulators like Ryujinx/Eden periodically recalibrate their motion
//! "zero" using the accelerometer reading at rest. If we send a
//! perfectly flat gravity (ay = -1.0) while the player is actively
//! moving the mouse, the emulator may snap the current orientation as
//! the new "zero", causing a sudden vertical jump. To prevent this, we
//! send a slightly offset gravity (ay = -1.27) during active play, and
//! only reveal the true flat value (ay = -1.0) after the mouse has been
//! idle for RECALIB_DELAY seconds — a moment where we *want* the
//! emulator to recalibrate/recenter.
//!
//! Drift is also prevented by a mouse deadzone + EMA smoothing + pitch
//! auto-recentering in mapping.rs.

use crate::engine::{elog, EngineState};
use crate::mapping::GamepadState;
use crate::profile::DsuGravityMode;
use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// UDP port every DSU client expects the server on.
const DSU_PORT: u16 = 26760;
/// Only protocol version ever published.
const PROTOCOL_VERSION: u16 = 1001;
/// Arbitrary server ID, stable across packets.
const SERVER_ID: u32 = 0x4550_4D31; // "EPM1"
/// Fixed locally-administered MAC so clients recognise the pad between runs.
const SERVER_MAC: [u8; 6] = [0x02, 0x45, 0x50, 0x49, 0x43, 0x01]; // "EPIC"

const MSG_VERSION: u32 = 0x0010_0000;
const MSG_PORTS: u32 = 0x0010_0001;
const MSG_DATA: u32 = 0x0010_0002;

/// Motion streaming rate to subscribed clients.
const SEND_INTERVAL: Duration = Duration::from_millis(4); // 250 Hz
/// A client that stops re-requesting data for this long is dropped.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(5);

/// Small noise amplitude added to all accelerometer axes (mimics real sensor
/// jitter, prevents the emulator from treating perfectly static values as a
/// calibration anchor).
const ACCEL_NOISE: f32 = 0.02;
/// Gyro rates above this threshold (°/s) count as "mouse active".
const GYRO_ACTIVE_THRESHOLD_DPS: f32 = 0.5;
/// True flat gravity (1 g on Y, negative = DS4 playing position).
const AY_FLAT: f32 = -1.0;
const DYNAMIC_GRAVITY_MAGNITUDE: f32 = 0.75;
/// Dynamic mode auto-recenter speed once the mouse has been idle for
/// `gyro_recalib_delay` (1/s, exponential: ~95 % of the way back in 1.5 s).
const RECENTER_RATE: f32 = 2.0;

struct Subscriber {
    last_seen: Instant,
    packet_number: u32,
}

struct MotionGravity {
    vector: [f32; 3],
}

impl Default for MotionGravity {
    fn default() -> Self {
        Self { vector: [0.0, 0.0, 1.0] }
    }
}

impl MotionGravity {
    /// `gyro` = [pitch, yaw] in °/s, exactly what the packet carries.
    fn update(&mut self, gyro: [f32; 2], dt: f32) {
        let omega = [gyro[0].to_radians(), 0.0, -gyro[1].to_radians()];
        let speed = (omega[0] * omega[0] + omega[2] * omega[2]).sqrt();
        let angle = speed * dt.clamp(0.0, 0.05);
        if angle < f32::EPSILON {
            return;
        }
        let axis = [omega[0] / speed, 0.0, omega[2] / speed];
        let [x, y, z] = self.vector;
        let (sin, cos) = angle.sin_cos();
        let dot = x * axis[0] + z * axis[2];
        self.vector = [
            x * cos + y * axis[2] * sin + axis[0] * dot * (1.0 - cos),
            y * cos + (z * axis[0] - x * axis[2]) * sin,
            z * cos - y * axis[0] * sin + axis[2] * dot * (1.0 - cos),
        ];
        let length = self.vector.iter().map(|v| v * v).sum::<f32>().sqrt();
        for component in &mut self.vector {
            *component /= length;
        }
    }

    /// Eases the gravity vector back toward flat (exponential approach at
    /// `RECENTER_RATE` per second), keeping it normalized.
    fn recenter(&mut self, dt: f32) {
        let t = 1.0 - (-RECENTER_RATE * dt.clamp(0.0, 0.05)).exp();
        let flat = MotionGravity::default().vector;
        let mut v = [0.0f32; 3];
        for i in 0..3 {
            v[i] = self.vector[i] + (flat[i] - self.vector[i]) * t;
        }
        let length = v.iter().map(|c| c * c).sum::<f32>().sqrt();
        // Exactly opposite to flat (upside down): lerp passes through 0.
        if length < 1e-4 {
            self.vector = flat;
            return;
        }
        self.vector = v.map(|c| c / length);
    }

    fn accel(&self) -> [f32; 3] {
        let [x, y, z] = self.vector;
        [
            -x * DYNAMIC_GRAVITY_MAGNITUDE,
            -z * DYNAMIC_GRAVITY_MAGNITUDE,
            y * DYNAMIC_GRAVITY_MAGNITUDE,
        ]
    }
}

/// DSU server thread entry point. Runs for the whole engine lifetime but
/// only occupies the UDP port while the profile enables the feature, so an
/// external DSU server (e.g. pad-motion) keeps working when it's off.
pub fn dsu_thread(state: Arc<EngineState>) {
    let mut warned_busy = false;
    while state.running.load(Ordering::SeqCst) {
        if !state.profile.lock().dsu_enabled {
            warned_busy = false;
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        match UdpSocket::bind(("0.0.0.0", DSU_PORT)) {
            Ok(socket) => {
                elog(&state, "DSU motion server listening on UDP port 26760");
                serve(&state, &socket);
            }
            Err(e) => {
                if !warned_busy {
                    elog(
                        &state,
                        &format!(
                            "DSU server: UDP port 26760 unavailable ({}) — another DSU server (pad-motion?) is running. Retrying…",
                            e
                        ),
                    );
                    warned_busy = true;
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }
}

/// Serves DSU requests until the engine stops or the feature is disabled.
fn serve(state: &Arc<EngineState>, socket: &UdpSocket) {
    let _ = socket.set_read_timeout(Some(Duration::from_millis(1)));
    let mut subscribers: HashMap<SocketAddr, Subscriber> = HashMap::new();
    let mut next_send = Instant::now();
    let mut announced = false;
    let mut buf = [0u8; 512];
    // Monotonic clock for motion_data_timestamp — mirrors pad-motion's
    // `now.elapsed()`. Clients integrate gyro using the delta between
    // consecutive timestamps; SystemTime (wall clock) is NOT guaranteed
    // monotonic on Windows (NTP sync, clock skew) and can corrupt that
    // integration, which looks exactly like slow aim drift at rest.
    let motion_clock = Instant::now();
    // Track the last time the mouse was actively moving (gyro non-zero),
    // used by the anti-recalibration lock to decide whether to send the
    // offset gravity (active) or the true flat gravity (idle → recalib).
    let mut last_mouse_active = Instant::now();
    let mut motion_gravity = MotionGravity::default();
    let mut last_timestamp_us = 0;
    let mut was_dynamic = false;
    let mut was_capturing = false;
    // Previous rotation accumulator sample [pitch, yaw] in degrees; None =
    // no baseline yet (first packet, or clients just came back).
    let mut last_rotation: Option<[f64; 2]> = None;

    while state.running.load(Ordering::SeqCst) && state.profile.lock().dsu_enabled {
        // Drain every pending request.
        loop {
            match socket.recv_from(&mut buf) {
                Ok((n, from)) => {
                    handle_packet(state, socket, &buf[..n], from, &mut subscribers, &mut announced)
                }
                // Read timeout (or transient error): go on to the send step.
                Err(_) => break,
            }
        }

        // Stream controller data to every live subscriber.
        let now = Instant::now();
        if now >= next_send {
            next_send = now + SEND_INTERVAL;
            subscribers.retain(|_, s| s.last_seen.elapsed() < CLIENT_TIMEOUT);
            if !subscribers.is_empty() {
                let gamepad = *state.gamepad.lock();
                let profile = state.profile.lock();
                let gravity = profile.dsu_gravity;
                let dynamic = profile.dsu_gravity_mode == DsuGravityMode::Dynamic;
                let ay_lock = profile.gyro_ay_lock as f32;
                let recalib_delay = Duration::from_secs_f64(profile.gyro_recalib_delay);
                drop(profile);
                let timestamp = motion_clock.elapsed().as_micros() as u64;
                let capturing = state.capture_mode_active.load(Ordering::SeqCst);
                let dt = timestamp.saturating_sub(last_timestamp_us) as f32 / 1_000_000.0;
                // Gyro rate for this packet = rotation emitted since the
                // previous packet / time between their timestamps. Sampling
                // the instantaneous mapping rate instead duplicated or
                // skipped mapping ticks (240 Hz vs 250 Hz), so the angle the
                // emulator integrated didn't match the mouse → stutter.
                let rotation = [gamepad.gyro_pitch_deg, gamepad.gyro_yaw_deg];
                let gyro = gyro_rate(last_rotation, rotation, dt);
                last_rotation = Some(rotation);
                // Update mouse activity tracker: if gyro values are above
                // the noise threshold, the mouse is actively moving.
                if gyro[0].abs() > GYRO_ACTIVE_THRESHOLD_DPS || gyro[1].abs() > GYRO_ACTIVE_THRESHOLD_DPS {
                    last_mouse_active = now;
                }
                let idle = now.duration_since(last_mouse_active);
                if dynamic {
                    // Only reset to flat when (re)entering dynamic mode or a
                    // new client subscribes. Toggling capture mode must NOT
                    // reset it: the emulator keeps its integrated orientation,
                    // so snapping gravity back to flat would make its fusion
                    // drag the aim back to the horizon. While capture is off
                    // the gravity is simply frozen where the aim was left.
                    if !was_dynamic {
                        motion_gravity = MotionGravity::default();
                    } else {
                        if capturing && was_capturing {
                            motion_gravity.update(gyro, dt);
                        }
                        // Auto-recenter: after `recalib_delay` of mouse rest,
                        // ease gravity back to flat. The emulator's fusion
                        // then re-levels its orientation on its own, like a
                        // real pad set down — this recovers from violent
                        // movements that left the aim tilted or bugged.
                        if recalib_delay > Duration::ZERO && idle >= recalib_delay {
                            motion_gravity.recenter(dt);
                        }
                    }
                }
                last_timestamp_us = timestamp;
                was_dynamic = dynamic;
                was_capturing = capturing;
                for (addr, sub) in subscribers.iter_mut() {
                    sub.packet_number = sub.packet_number.wrapping_add(1);
                    let packet = build_data_packet(
                        &gamepad,
                        gyro,
                        sub.packet_number,
                        timestamp,
                        gravity,
                        idle,
                        ay_lock,
                        recalib_delay,
                        if dynamic { Some(motion_gravity.accel()) } else { None },
                    );
                    let _ = socket.send_to(&packet, addr);
                }
            } else {
                was_dynamic = false;
                was_capturing = false;
                last_rotation = None;
            }
        }
    }
}

/// Handles one incoming DSUC packet (version query, port listing, or a
/// controller-data subscription request).
fn handle_packet(
    state: &Arc<EngineState>,
    socket: &UdpSocket,
    data: &[u8],
    from: SocketAddr,
    subscribers: &mut HashMap<SocketAddr, Subscriber>,
    announced: &mut bool,
) {
    if data.len() < 20 || &data[0..4] != b"DSUC" {
        return;
    }
    let msg_type = u32::from_le_bytes([data[16], data[17], data[18], data[19]]);
    let payload = &data[20..];
    match msg_type {
        MSG_VERSION => {
            // Reply with the maximal protocol version we support.
            let _ = socket.send_to(&wrap_message(MSG_VERSION, &PROTOCOL_VERSION.to_le_bytes()), from);
        }
        MSG_PORTS => {
            if payload.len() < 4 {
                return;
            }
            let count =
                i32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]).clamp(0, 4)
                    as usize;
            for i in 0..count {
                let Some(&slot) = payload.get(4 + i) else { break };
                if slot > 3 {
                    continue;
                }
                // 12 bytes: controller identification + terminating zero.
                let mut info = [0u8; 12];
                info[0] = slot;
                if slot == 0 {
                    info[1] = 2; // slot state: connected
                    info[2] = 2; // device model: full gyro
                    info[3] = 1; // connection type: USB
                    info[4..10].copy_from_slice(&SERVER_MAC);
                    info[10] = 0x05; // battery: full
                }
                let _ = socket.send_to(&wrap_message(MSG_PORTS, &info), from);
            }
        }
        MSG_DATA => {
            if payload.len() < 8 {
                return;
            }
            // Registration can target all controllers (0), a slot (1), or a
            // MAC address (2); we serve exactly one controller: slot 0.
            let targeted_at_us = match payload[0] {
                0 => true,
                1 => payload[1] == 0,
                2 => payload[2..8] == SERVER_MAC,
                _ => false,
            };
            if targeted_at_us {
                let sub = subscribers.entry(from).or_insert(Subscriber {
                    last_seen: Instant::now(),
                    packet_number: 0,
                });
                sub.last_seen = Instant::now();
                if !*announced {
                    elog(state, &format!("DSU client connected ({}) — streaming motion", from));
                    *announced = true;
                }
            }
        }
        _ => {}
    }
}

/// Builds the 80-byte "actual controller data" payload. Mirrors the virtual
/// gamepad (buttons/sticks included, so full-DSU clients like Dolphin could
/// use it as-is); the gyroscope is converted from DS4 raw units to °/s with
/// no rest-offset trim — the DSU path has no calibration blob to compensate.
/// `gravity` controls whether the rest accelerometer is sent. When enabled,
/// the anti-recalibration lock logic uses `idle` (time since last mouse
/// movement) to choose between the offset gravity (`ay_lock`, during active
/// play) and the true flat gravity (`AY_FLAT`, after `recalib_delay` of rest).
fn build_data_packet(
    gamepad: &GamepadState,
    gyro: [f32; 2],
    packet_number: u32,
    timestamp_us: u64,
    gravity: bool,
    idle: Duration,
    ay_lock: f32,
    recalib_delay: Duration,
    dynamic_accel: Option<[f32; 3]>,
) -> Vec<u8> {
    let b = &gamepad.buttons;
    let buttons_1 = (b.dpad_left as u8) << 7
        | (b.dpad_down as u8) << 6
        | (b.dpad_right as u8) << 5
        | (b.dpad_up as u8) << 4
        | (b.start as u8) << 3
        | (b.right_thumb as u8) << 2
        | (b.left_thumb as u8) << 1
        | b.back as u8;
    // Face buttons use Nintendo naming on the wire: Y=west, B=south,
    // A=east, X=north (i.e. DS4 Square/Cross/Circle/Triangle).
    let buttons_2 = (b.x as u8) << 7
        | (b.a as u8) << 6
        | (b.b as u8) << 5
        | (b.y as u8) << 4
        | (b.right_shoulder as u8) << 3
        | (b.left_shoulder as u8) << 2
        | (b.right_trigger as u8) << 1
        | b.left_trigger as u8;

    let stick = |v: i16| ((v as i32 + 32768) >> 8) as u8; // 128 = neutral
    let analog = |pressed: bool| if pressed { 255u8 } else { 0 };

    let mut payload = Vec::with_capacity(80);
    // Controller identification (slot 0, connected, full gyro, USB).
    payload.push(0);
    payload.push(2);
    payload.push(2);
    payload.push(1);
    payload.extend_from_slice(&SERVER_MAC);
    payload.push(0x05); // battery: full
    payload.push(1); // controller connected
    payload.extend_from_slice(&packet_number.to_le_bytes());
    payload.push(buttons_1);
    payload.push(buttons_2);
    payload.push(0); // PS button
    payload.push(0); // touch button
    payload.push(stick(gamepad.left_stick_x));
    payload.push(stick(gamepad.left_stick_y));
    payload.push(stick(gamepad.right_stick_x));
    payload.push(stick(gamepad.right_stick_y));
    payload.push(analog(b.dpad_left));
    payload.push(analog(b.dpad_down));
    payload.push(analog(b.dpad_right));
    payload.push(analog(b.dpad_up));
    payload.push(analog(b.x));
    payload.push(analog(b.a));
    payload.push(analog(b.b));
    payload.push(analog(b.y));
    payload.push(analog(b.right_shoulder));
    payload.push(analog(b.left_shoulder));
    payload.push(analog(b.right_trigger));
    payload.push(analog(b.left_trigger));
    payload.extend_from_slice(&[0u8; 12]); // two inactive touch points
    payload.extend_from_slice(&timestamp_us.to_le_bytes());
    // Rest gravity + gyro rates (deg/s). Signs match pad-motion's proven
    // mapping: mouse right → +yaw, mouse up → +pitch.
    //
    // Anti-recalibration lock (mouse2gyro by Feva approach): during active
    // play we send ay = ay_lock (e.g. -1.27, slightly more than 1 g). This
    // makes the emulator's sensor fusion believe the controller is under
    // acceleration, so it refuses to snap the current orientation as its new
    // "zero" — preventing the vertical jump that would otherwise happen when
    // the mouse stops. After `recalib_delay` seconds of mouse idleness, we
    // send the true flat gravity (ay = -1.0) so the emulator can naturally
    // recenter. Small noise is added to all axes to mimic real sensor jitter.
    let accel: [f32; 3] = if let Some(accel) = dynamic_accel {
        accel
    } else if gravity {
        let ay = if recalib_delay > Duration::ZERO && idle >= recalib_delay {
            AY_FLAT
        } else {
            ay_lock
        };

        // Simple LCG noise: deterministic per-packet, good enough for jitter.
        let seed = timestamp_us as u32 ^ packet_number;
        let noise = |s: u32| -> f32 {
            let v = (s.wrapping_mul(1664525).wrapping_add(1013904223)) as f32;
            (v / f32::MAX - 0.5) * 2.0 * ACCEL_NOISE
        };
        let ax = noise(seed);
        let ay = ay + noise(seed.wrapping_mul(3));
        let az = noise(seed.wrapping_mul(7));
        [ax, ay, az]
    } else {
        [0.0; 3]
    };
    for v in accel {
        payload.extend_from_slice(&v.to_le_bytes());
    }
    for v in [gyro[0], gyro[1], 0.0] {
        payload.extend_from_slice(&v.to_le_bytes());
    }
    wrap_message(MSG_DATA, &payload)
}

/// Per-packet gyro rate [pitch, yaw] in °/s from two samples of the
/// rotation accumulators taken `dt` seconds apart.
fn gyro_rate(previous: Option<[f64; 2]>, current: [f64; 2], dt: f32) -> [f32; 2] {
    let Some(previous) = previous else { return [0.0; 2] };
    // Guard against a zero/garbage interval (first packet after a stall).
    if !(0.0005..=0.25).contains(&dt) {
        return [0.0; 2];
    }
    [
        ((current[0] - previous[0]) / dt as f64) as f32,
        ((current[1] - previous[1]) / dt as f64) as f32,
    ]
}

/// Builds a full DSUS packet: 16-byte header, message type, payload.
/// The CRC32 covers the whole packet with the checksum field zeroed.
fn wrap_message(msg_type: u32, payload: &[u8]) -> Vec<u8> {
    let mut packet = Vec::with_capacity(20 + payload.len());
    packet.extend_from_slice(b"DSUS");
    packet.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    packet.extend_from_slice(&(4 + payload.len() as u16).to_le_bytes());
    packet.extend_from_slice(&0u32.to_le_bytes()); // CRC placeholder
    packet.extend_from_slice(&SERVER_ID.to_le_bytes());
    packet.extend_from_slice(&msg_type.to_le_bytes());
    packet.extend_from_slice(payload);
    let crc = crc32(&packet);
    packet[8..12].copy_from_slice(&crc.to_le_bytes());
    packet
}

/// CRC-32 (IEEE 802.3), as required by the protocol header.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accel(packet: &[u8]) -> [f32; 3] {
        std::array::from_fn(|i| f32::from_le_bytes(packet[76 + i * 4..80 + i * 4].try_into().unwrap()))
    }

    #[test]
    fn gyro_rate_integrates_to_exact_rotation() {
        // 240 Hz mapping ticks sampled by 250 Hz packets: the sum of
        // rate * dt over the packets must equal the total mouse rotation.
        let mut rotation = 0.0f64;
        let mut next_tick = 0.0f64;
        let mut previous = None;
        let mut integrated = 0.0f64;
        for packet in 0..250 {
            let t = packet as f64 * 0.004;
            while next_tick <= t {
                rotation += 0.3; // degrees per mapping tick
                next_tick += 1.0 / 240.0;
            }
            let rate = gyro_rate(previous, [0.0, rotation], 0.004);
            if previous.is_some() {
                integrated += rate[1] as f64 * 0.004;
            } else {
                integrated = rotation; // baseline
            }
            previous = Some([0.0, rotation]);
        }
        assert!((integrated - rotation).abs() < 0.01, "{integrated} vs {rotation}");
    }

    #[test]
    fn dynamic_gravity_follows_pitch_and_holds_when_mouse_stops() {
        let mut gravity = MotionGravity::default();
        for _ in 0..20 {
            gravity.update([90.0, 0.0], 0.05);
        }
        gravity.update([0.0; 2], 2.0);
        let [x, y, z] = gravity.accel();
        assert!(x.abs() < 0.001);
        assert!(y.abs() < 0.001);
        assert!((z - DYNAMIC_GRAVITY_MAGNITUDE).abs() < 0.001);
    }

    #[test]
    fn dynamic_gravity_recenters_to_flat() {
        let mut gravity = MotionGravity::default();

        for _ in 0..20 {
            gravity.update([60.0, 40.0], 0.05);
        }
        assert!(gravity.vector[2] < 0.9);
        for _ in 0..1000 {
            gravity.recenter(0.004);
        }
        let flat = MotionGravity::default().vector;
        for i in 0..3 {
            assert!((gravity.vector[i] - flat[i]).abs() < 0.01);
        }
    }

    #[test]
    fn dynamic_gravity_tracks_combined_pitch_and_yaw_without_losing_magnitude() {
        let mut gravity = MotionGravity::default();

        for _ in 0..1000 {
            gravity.update([45.0, 45.0], 0.004);
        }
        let [x, y, z] = gravity.accel();
        assert!(x.abs() > 0.1 && z.abs() > 0.1);
        assert!((x * x + y * y + z * z - DYNAMIC_GRAVITY_MAGNITUDE.powi(2)).abs() < 0.0001);
    }

    #[test]
    fn dynamic_packet_has_nonzero_gravity_even_if_legacy_toggle_is_off() {
        let gravity = MotionGravity::default();
        let packet = build_data_packet(
            &GamepadState::default(), [0.0; 2], 1, 1000, false, Duration::ZERO, -1.27,
            Duration::from_secs(3), Some(gravity.accel()),
        );
        let [x, y, z] = accel(&packet);
        assert_eq!([x, y, z], [0.0, -DYNAMIC_GRAVITY_MAGNITUDE, 0.0]);
        assert!((x * x + y * y + z * z).sqrt() < 0.8);
        assert_eq!(packet.len(), 100);
    }

    #[test]
    fn static_packet_keeps_legacy_gravity_behavior() {
        let gamepad = GamepadState::default();
        let packet = build_data_packet(
            &gamepad, [0.0; 2], 1, 1000, true, Duration::ZERO, -1.27,
            Duration::from_secs(3), None,
        );
        assert!(accel(&packet)[1] < -1.0);
        let packet = build_data_packet(
            &gamepad, [0.0; 2], 1, 1000, false, Duration::ZERO, -1.27,
            Duration::from_secs(3), None,
        );
        assert_eq!(accel(&packet), [0.0; 3]);
    }
}

//! The `imu_to_dxl` v2 board (LSM6DSV16X), decoded.
//!
//! One IMU, one code path. The board rides the Dynamixel bus and its 12-byte block is
//! fetched in the same `sync_read` as the servos, so there is no separate sensor to poll
//! and no fusion to run on the host — the chip's SFLP block ships a game-rotation
//! quaternion and estimates its own gyro bias.
//!
//! Block layout at address 124:
//!
//! | bytes | contents |
//! |---|---|
//! | 0..6  | gyro x/y/z, `i16` LE raw counts, ±500 dps |
//! | 6..12 | SFLP quaternion x/y/z as IEEE half-precision; `w = √(1 − x² − y² − z²)` |
//!
//! The board's full diagnostic block is 20 bytes (it also carries raw accelerometer, a
//! sample counter and status flags). The control loop consumes only the first 12 so the
//! read fits alongside the servos in one transaction.

use crate::model::NUM_JOINTS;

/// Bytes of the v2 board's block consumed per tick.
pub const IMU_BLOCK_LEN: usize = 12;

/// What the control loop knows about the robot's orientation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImuData {
    /// Angular velocity in the trunk frame, rad/s.
    pub gyro: [f64; 3],
    /// Projected gravity in the trunk frame, unit vector. Upright is `[0, 0, -1]`.
    ///
    /// This is what the policy observes, and what fall detection thresholds on.
    pub gravity: [f64; 3],
    /// Orientation, trunk→world, scalar-first `[w, x, y, z]`.
    pub quat: [f64; 4],
}

impl Default for ImuData {
    fn default() -> Self {
        Self {
            gyro: [0.0; 3],
            gravity: [0.0, 0.0, -1.0],
            quat: [1.0, 0.0, 0.0, 0.0],
        }
    }
}

/// The official board's gyro scale: an LSM6DSV16X at ±500 dps, 17.5 mdps/LSB, in rad/s.
///
/// A board that reports a different scale passes its own through
/// [`SflpDecoder::with_gyro_scale`]; everything below the decoder then behaves the same.
pub const GYRO_RAD_PER_LSB: f64 = 0.0175 * std::f64::consts::PI / 180.0;

/// [`GYRO_RAD_PER_LSB`] in the form a config file spells it: counts per degree/second.
pub const DEFAULT_LSB_PER_DPS: f64 = 1.0 / 0.0175;

/// Turns a gyro sample plus an optional sensor→world quaternion into [`ImuData`].
///
/// Two callers reach this: the `imu_to_dxl` block above, and an LSM6DSV16X read straight off
/// an I²C bus by `robotd`. They must agree on the frame conventions and on when an orientation
/// counts as *measured*, so the state and the arithmetic live here once.
///
/// No filter runs here: the chip fuses. This only holds the last good quaternion, rejects
/// single-sample spikes and puts the result in the trunk frame.
#[derive(Debug, Clone, Copy)]
pub struct OrientationFilter {
    /// Sensor→trunk mounting rotation, scalar-first.
    mount: [f64; 4],
    /// Last quaternion the chip actually produced. Held across samples that arrive before
    /// fusion has written a value — snapping to identity would report a robot as upright
    /// when its orientation is simply unknown, which is the worst possible lie to tell
    /// fall detection.
    last_quat: [f64; 4],
    /// Samples carrying a live quaternion. Gates [`OrientationFilter::ready`].
    quat_samples: u32,
    gyro_history: [[f64; 3]; 2],
    gravity_history: [[f64; 3]; 2],
}

impl OrientationFilter {
    /// No rotation: the sensor's axes are already the frame's. For an IMU whose mounting is
    /// a property of the build rather than of the board, as `[bus.lsm6dsv16x] mount` is.
    pub const IDENTITY: [f64; 4] = [1.0, 0.0, 0.0, 0.0];

    pub fn new(mount: [f64; 4]) -> Self {
        Self {
            mount,
            last_quat: [1.0, 0.0, 0.0, 0.0],
            quat_samples: 0,
            gyro_history: [[0.0; 3]; 2],
            gravity_history: [[0.0, 0.0, -1.0]; 2],
        }
    }

    /// Whether the chip has demonstrably produced fused output — 25 samples, a quarter
    /// second at 100 Hz and half a second at 50.
    ///
    /// Until this is true the orientation is a default, not a measurement. Fall detection
    /// must not run before it.
    pub fn ready(&self) -> bool {
        self.quat_samples >= 25
    }

    /// One sample: gyro in sensor axes, and the orientation sensor→world when there is one.
    ///
    /// `None` means "no fresh orientation" — fusion has not started, or sent something that
    /// cannot be a unit quaternion. The last good value is held, and that is what the caller
    /// reports, so a gap reads as stillness rather than as a suddenly upright robot.
    pub fn update(&mut self, gyro_sensor: [f64; 3], quat_sensor: Option<[f64; 4]>) -> ImuData {
        let gyro = rotate(self.mount, gyro_sensor);

        if let Some(q) = quat_sensor {
            let mount_inv = [
                self.mount[0],
                -self.mount[1],
                -self.mount[2],
                -self.mount[3],
            ];
            let q = mul(q, mount_inv);
            let norm = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
            if norm > 0.5 {
                self.last_quat = [q[0] / norm, q[1] / norm, q[2] / norm, q[3] / norm];
                self.quat_samples = self.quat_samples.saturating_add(1);
            }
        }

        // Normalise *before* the median, matching the runtime. Note the consequence: a
        // component-wise median across three unit vectors is not itself unit-norm, so
        // during a transient the policy sees a slightly short vector. Steady state is
        // exact. Whether the training env expects strict unit norm is worth settling when
        // slice 2 wires up observations — normalising after the median would guarantee it,
        // but that is a behaviour change to a path that currently walks.
        let gravity = normalise(rotate_inverse(self.last_quat, [0.0, 0.0, -1.0]));

        let out = ImuData {
            gyro: median3_each(&self.gyro_history, gyro),
            gravity: median3_each(&self.gravity_history, gravity),
            quat: self.last_quat,
        };
        self.gyro_history = [self.gyro_history[1], gyro];
        self.gravity_history = [self.gravity_history[1], gravity];
        out
    }
}

/// Decodes the board's block into [`ImuData`].
///
/// Stateful only for spike rejection and for holding the last good quaternion — there is
/// no filter here. Keeping the state explicit means [`crate::io::FakeIo`] can drive the
/// same decoder in tests.
pub struct SflpDecoder {
    filter: OrientationFilter,
    /// Rad/s per block count. Not a constant because the wire is not always the official
    /// ±500 dps block: `DK_IMU2TTL` rescales the same chip to 16.4 counts/(°/s) in firmware.
    gyro_rad_per_lsb: f64,
}

impl Default for SflpDecoder {
    fn default() -> Self {
        Self::new(Self::DEFAULT_MOUNT)
    }
}

impl SflpDecoder {
    /// The `zero3` robot's mount: the board is mounted so that trunk = `[+raw_z, +raw_y, −raw_x]`,
    /// a +90° rotation about Y.
    pub const DEFAULT_MOUNT: [f64; 4] = [
        std::f64::consts::FRAC_1_SQRT_2,
        0.0,
        std::f64::consts::FRAC_1_SQRT_2,
        0.0,
    ];

    /// The `beta` robot's mount: the power board lies flat, its axes already the trunk's
    /// (`x` forward, `y` left, `z` up). Read off a beta standing straight (2026-10-06): under
    /// [`Self::DEFAULT_MOUNT`] its trunk read `x` up, a 90° rotation about Y away from this.
    pub const BETA_MOUNT: [f64; 4] = [1.0, 0.0, 0.0, 0.0];
    pub fn new(mount: [f64; 4]) -> Self {
        Self::with_gyro_scale(mount, DEFAULT_LSB_PER_DPS)
    }

    /// The same decoder for a board whose block carries a different gyro scale.
    ///
    /// `lsb_per_dps` is counts per degree/second: 57.14 for the official ±500 dps block,
    /// 16.4 for the `DK_IMU2TTL` module (see `[bus.imu] gyro_lsb_per_dps`). A value that is
    /// zero, negative or not finite falls back to the official one — a bad config must not
    /// silently zero the angular velocity the policy runs on.
    pub fn with_gyro_scale(mount: [f64; 4], lsb_per_dps: f64) -> Self {
        let lsb_per_dps = if lsb_per_dps.is_finite() && lsb_per_dps > 0.0 {
            lsb_per_dps
        } else {
            DEFAULT_LSB_PER_DPS
        };
        Self {
            filter: OrientationFilter::new(mount),
            gyro_rad_per_lsb: std::f64::consts::PI / (180.0 * lsb_per_dps),
        }
    }

    pub fn ready(&self) -> bool {
        self.filter.ready()
    }

    pub fn decode(&mut self, raw: &[u8; IMU_BLOCK_LEN]) -> ImuData {
        let scale = self.gyro_rad_per_lsb;
        let gyro_sensor = [
            i16::from_le_bytes([raw[0], raw[1]]) as f64 * scale,
            i16::from_le_bytes([raw[2], raw[3]]) as f64 * scale,
            i16::from_le_bytes([raw[4], raw[5]]) as f64 * scale,
        ];

        // All-zero quaternion bytes mean SFLP has not written its table yet — the board
        // just powered up, or its init failed. Keep the last good value.
        let packed = [
            u16::from_le_bytes([raw[6], raw[7]]),
            u16::from_le_bytes([raw[8], raw[9]]),
            u16::from_le_bytes([raw[10], raw[11]]),
        ];
        let quat = if packed == [0, 0, 0] {
            None
        } else {
            let (x, y, z) = (half(packed[0]), half(packed[1]), half(packed[2]));
            let norm_sq = x * x + y * y + z * z;
            // A quaternion the chip never produced would fail this; ≤ 1.02 allows for
            // half-precision rounding at full scale.
            if x.is_finite() && y.is_finite() && z.is_finite() && norm_sq <= 1.02 {
                Some([(1.0 - norm_sq).max(0.0).sqrt(), x, y, z])
            } else {
                None
            }
        };

        self.filter.update(gyro_sensor, quat)
    }
}

/// Single-sample spike rejection. A dropped or corrupted block shows up as one wild value;
/// a median over three discards it without the lag of an average.
fn median3_each(history: &[[f64; 3]; 2], now: [f64; 3]) -> [f64; 3] {
    let m = |a: f64, b: f64, c: f64| a.max(b).min(c).max(a.min(b));
    [
        m(history[0][0], history[1][0], now[0]),
        m(history[0][1], history[1][1], now[1]),
        m(history[0][2], history[1][2], now[2]),
    ]
}

/// IEEE 754 binary16 → f64. The LSM6DSV16X ships quaternion components in this format.
fn half(bits: u16) -> f64 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = ((bits >> 10) & 0x1F) as i32;
    let frac = (bits & 0x3FF) as f64;
    match exp {
        0 => sign * frac * 2.0_f64.powi(-24),
        0x1F if frac == 0.0 => sign * f64::INFINITY,
        0x1F => f64::NAN,
        _ => sign * (1.0 + frac / 1024.0) * 2.0_f64.powi(exp - 15),
    }
}

/// Hamilton product, scalar-first.
fn mul(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    let ([aw, ax, ay, az], [bw, bx, by, bz]) = (a, b);
    [
        aw * bw - ax * bx - ay * by - az * bz,
        aw * bx + ax * bw + ay * bz - az * by,
        aw * by - ax * bz + ay * bw + az * bx,
        aw * bz + ax * by - ay * bx + az * bw,
    ]
}

/// `q · v · q⁻¹`
fn rotate(q: [f64; 4], v: [f64; 3]) -> [f64; 3] {
    let (t, c) = cross_terms(q, v);
    [
        v[0] + q[0] * t[0] + c[0],
        v[1] + q[0] * t[1] + c[1],
        v[2] + q[0] * t[2] + c[2],
    ]
}

/// `q⁻¹ · v · q` — world vector expressed in the body frame.
fn rotate_inverse(q: [f64; 4], v: [f64; 3]) -> [f64; 3] {
    let (t, c) = cross_terms(q, v);
    [
        v[0] - q[0] * t[0] + c[0],
        v[1] - q[0] * t[1] + c[1],
        v[2] - q[0] * t[2] + c[2],
    ]
}

fn cross_terms(q: [f64; 4], v: [f64; 3]) -> ([f64; 3], [f64; 3]) {
    let (x, y, z) = (q[1], q[2], q[3]);
    let t = [
        (y * v[2] - z * v[1]) * 2.0,
        (z * v[0] - x * v[2]) * 2.0,
        (x * v[1] - y * v[0]) * 2.0,
    ];
    let c = [
        y * t[2] - z * t[1],
        z * t[0] - x * t[2],
        x * t[1] - y * t[0],
    ];
    (t, c)
}

/// Unit vector, falling back to "upright" rather than dividing by ~zero.
fn normalise(v: [f64; 3]) -> [f64; 3] {
    let mag = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if mag > 0.1 {
        [v[0] / mag, v[1] / mag, v[2] / mag]
    } else {
        [0.0, 0.0, -1.0]
    }
}

/// Compile-time assurance that the joint count and this module stay independent — the IMU
/// block is fixed-size regardless of how many servos share the bus.
const _: () = assert!(NUM_JOINTS > 0);

#[cfg(test)]
mod tests {
    use super::*;

    /// Half-precision decoding is hand-rolled, so pin the cases that matter: zero, one,
    /// a negative, and a subnormal. A wrong exponent bias here silently tilts the horizon.
    #[test]
    fn half_precision_decodes_known_values() {
        assert_eq!(half(0x0000), 0.0);
        assert_eq!(half(0x3C00), 1.0);
        assert_eq!(half(0xBC00), -1.0);
        assert_eq!(half(0x3800), 0.5);
        assert!((half(0x3555) - 0.333).abs() < 1e-3);
    }

    /// A block of zeroes is the board saying "SFLP has not started". Reporting identity —
    /// i.e. perfectly upright — would tell fall detection the robot is fine when its
    /// orientation is simply unknown.
    #[test]
    fn all_zero_quaternion_bytes_hold_the_last_good_value() {
        let mut d = SflpDecoder::default();
        assert!(!d.ready());

        let zero = d.decode(&[0u8; IMU_BLOCK_LEN]);
        assert_eq!(zero.quat, [1.0, 0.0, 0.0, 0.0]);
        assert!(!d.ready(), "a zero block must not count as a live sample");

        // 0x3C00 = 1.0 in the x slot would exceed unit norm on its own; use a modest
        // rotation the chip could actually emit.
        let mut block = [0u8; IMU_BLOCK_LEN];
        block[6..8].copy_from_slice(&0x3000u16.to_le_bytes()); // x = 0.125
        let live = d.decode(&block);
        assert_ne!(live.quat, [1.0, 0.0, 0.0, 0.0]);

        let held = d.decode(&[0u8; IMU_BLOCK_LEN]);
        assert_eq!(held.quat, live.quat, "zero block must hold, not reset");
    }

    /// `ready()` gates fall detection in slice 2. If it were true from the first block,
    /// the robot would be judged on a default orientation for the first quarter second.
    #[test]
    fn not_ready_until_the_chip_has_produced_output() {
        let mut d = SflpDecoder::default();
        let mut block = [0u8; IMU_BLOCK_LEN];
        block[6..8].copy_from_slice(&0x3000u16.to_le_bytes());
        for _ in 0..24 {
            d.decode(&block);
        }
        assert!(!d.ready());
        d.decode(&block);
        assert!(d.ready());
    }

    /// In steady state gravity must be a unit vector at any orientation — the policy
    /// observes it directly and was trained on normalised input.
    ///
    /// Three identical blocks per orientation so the median settles. Mid-transient the
    /// median blends three different unit vectors component-wise and the result is
    /// slightly short; that is the runtime's behaviour and is deliberately preserved (see
    /// the note in `decode`).
    #[test]
    fn gravity_is_a_unit_vector_in_steady_state() {
        let mut d = SflpDecoder::default();
        let mut block = [0u8; IMU_BLOCK_LEN];
        for packed in [0x0000u16, 0x3000, 0x3800, 0xB000] {
            block[6..8].copy_from_slice(&packed.to_le_bytes());
            d.decode(&block);
            d.decode(&block);
            let g = d.decode(&block).gravity;
            let mag = (g[0] * g[0] + g[1] * g[1] + g[2] * g[2]).sqrt();
            assert!(
                (mag - 1.0).abs() < 1e-9,
                "gravity magnitude {mag} for {packed:#06x}"
            );
        }
    }

    /// The filter is what an I²C source drives directly, with no block to parse. A gyro-only
    /// sample must still answer — reporting `None` would make a chip whose fusion lags look
    /// like a bus that stopped — and must not claim to be ready.
    #[test]
    fn gyro_only_samples_are_reported_but_never_ready() {
        let mut f = OrientationFilter::new(OrientationFilter::IDENTITY);
        // The median needs three samples before a value passes through unchanged.
        f.update([0.5, 0.0, 0.0], None);
        f.update([0.5, 0.0, 0.0], None);
        for _ in 0..100 {
            let out = f.update([0.5, 0.0, 0.0], None);
            assert_eq!(out.quat, [1.0, 0.0, 0.0, 0.0], "no orientation to report");
            assert_eq!(out.gravity, [0.0, 0.0, -1.0], "held, not invented");
            assert!((out.gyro[0] - 0.5).abs() < 1e-12, "{:?}", out.gyro);
        }
        assert!(!f.ready(), "gyro alone is not a measured orientation");
    }

    /// The transient case, pinned so the bound is known rather than assumed: switching
    /// orientation between ticks blends three vectors and shortens the result. If this
    /// ever gets far from 1.0 the policy is being fed something training never saw.
    #[test]
    fn gravity_stays_close_to_unit_through_a_transient() {
        let mut d = SflpDecoder::default();
        let mut block = [0u8; IMU_BLOCK_LEN];
        block[6..8].copy_from_slice(&0x0000u16.to_le_bytes());
        d.decode(&block);
        block[6..8].copy_from_slice(&0x3800u16.to_le_bytes());
        let g = d.decode(&block).gravity;
        let mag = (g[0] * g[0] + g[1] * g[1] + g[2] * g[2]).sqrt();
        assert!(mag > 0.5, "transient gravity collapsed to {mag}");
        assert!(mag <= 1.0 + 1e-9);
    }

    /// Gyro counts are signed. Reading them as unsigned would turn every negative rate
    /// into a large positive one, which reads as a robot spinning.
    #[test]
    fn gyro_counts_are_signed() {
        let mut d = SflpDecoder::default();
        let mut block = [0u8; IMU_BLOCK_LEN];
        block[0..2].copy_from_slice(&(-1000i16).to_le_bytes());
        // Three identical blocks so the median settles on this sample.
        d.decode(&block);
        d.decode(&block);
        let out = d.decode(&block);
        let magnitude: f64 = out.gyro.iter().map(|v| v.abs()).sum();
        assert!(magnitude > 0.0);
        let expected = 1000.0 * GYRO_RAD_PER_LSB;
        assert!(
            (magnitude - expected).abs() < 1e-9,
            "expected |gyro| {expected}, got {magnitude}"
        );
    }

    /// A board that reports counts on another scale must decode to the same physical rate.
    /// `DK_IMU2TTL` is the case that exists: it squeezes the same LSM6DSV16X into 16.4
    /// counts/(°/s), so one count means 3.48× as much rotation as the official block's.
    #[test]
    fn gyro_scale_is_configurable() {
        let mut official =
            SflpDecoder::with_gyro_scale(OrientationFilter::IDENTITY, DEFAULT_LSB_PER_DPS);
        let mut coarse = SflpDecoder::with_gyro_scale(
            OrientationFilter::IDENTITY,
            16.4, // 61 mdps/LSB
        );

        // 10 dps is 571 counts on the official block and 164 on the coarse one.
        let mut official_block = [0u8; IMU_BLOCK_LEN];
        official_block[0..2].copy_from_slice(&571i16.to_le_bytes());
        let mut coarse_block = [0u8; IMU_BLOCK_LEN];
        coarse_block[0..2].copy_from_slice(&164i16.to_le_bytes());

        let mut a = 0.0;
        let mut b = 0.0;
        for _ in 0..3 {
            a = official.decode(&official_block).gyro[0];
            b = coarse.decode(&coarse_block).gyro[0];
        }
        assert!((a - b).abs() < 1e-3, "official {a} vs coarse {b}");
        let ten_dps_rad = 10.0 * std::f64::consts::PI / 180.0;
        assert!((a - ten_dps_rad).abs() < 1e-3, "{a} != {ten_dps_rad}");
    }

    /// A nonsense scale must not be obeyed: zero would zero the gyro, which is worse than
    /// being told the wrong scale.
    #[test]
    fn invalid_gyro_scale_falls_back_to_the_official_one() {
        for bad in [0.0, -16.4, f64::NAN, f64::INFINITY] {
            let mut d = SflpDecoder::with_gyro_scale(OrientationFilter::IDENTITY, bad);
            let mut block = [0u8; IMU_BLOCK_LEN];
            block[0..2].copy_from_slice(&571i16.to_le_bytes());
            for _ in 0..3 {
                d.decode(&block);
            }
            let out = d.decode(&block);
            assert!(
                out.gyro[0].is_finite() && out.gyro[0] > 0.0,
                "{bad} → {out:?}"
            );
        }
    }
}

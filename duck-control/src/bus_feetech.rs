//! The Feetech STS bus, for a robot built on HD-1910 servos.
//!
//! The same seam as [`crate::bus`], a different wire: SCS/STS protocol v1 (`FF FF ID LEN
//! INSTR … CHK`) instead of Dynamixel 2.0, and one 15-byte block per servo instead of the
//! twelve bytes an XL330 serves. Position converts exactly as it does there —
//! `rad = 2π·raw/4096 − π`, 2048 is zero — because both families count 4096 steps per turn.
//! What differs is where the numbers live and how they are signed, and that is the whole of
//! this module.
//!
//! **Velocity does not.** A count of `present_speed` is one step/s or fifty, depending on bit
//! 2 of the servo's `phase` register ([`PHASE_SPEED_UNITS_50`]). The HD-1910 ships with it set,
//! so this backend divides by the unit each servo reports rather than assuming one.
//!
//! **The block is one transaction.** `sync_read @56 len 15` returns position, speed, load,
//! supply voltage, temperature, status, moving and current together, so
//! [`RobotIo::slow_sensors`] is free: it answers from the last tick's block rather than
//! paying a second read, which is what the Dynamixel backend has to do for registers
//! 144–146. Fifteen servos answer that one instruction back to back, which turned out to be
//! one servo too many on this wire — see [`READ_GROUPS`] for why the tick asks three times
//! instead.
//!
//! **Direction is a setting, not a fact.** HD-1910 counts the opposite way from the XL330 on
//! all fifteen joints of a stock Microduck build (measured 2026-09-20), so `directions` is a
//! per-joint sign applied on the way in and out. It is configuration because a replacement
//! servo, a different horn spline or a rebuilt leg can be the other way round, and the
//! control loop must not have to know.
//!
//! **The IMU is either on this bus or behind [`ImuSource`].** Two boards exist: `DK_IMU2TTL` /
//! `imu_to_dxl`, which answers as a servo at ID 200 with a 15-byte block at the same address 56
//! (so it is read in one extra `sync_read` and decoded here), and a bare LSM6DSV16X on I²C,
//! which `robotd` serves on its own thread behind the trait. `[bus.imu] source` picks one; a
//! robot with neither runs on [`NoImu`].
//!
//! **Two things on [`RobotIo`] that this backend deliberately leaves at their defaults.**
//! `set_goal_pwm` is the Dynamixel duty-cycle ceiling that holds the motor at
//! [`crate::model::MOTOR_MAX_V`] whatever the pack's charge; the STS has no duty register, and
//! its nearest equivalent (`torque_limit`, address 48) caps torque rather than voltage — which
//! would take away torque the HD-1910 training model deliberately scales with the pack
//! (`vin_range`, `vin_drop_resistance_range`). Nothing writes it while
//! `bus.battery_voltage_based_pwm_limit` is off, which is its default. `impact_guard` is an
//! XL330 register with no STS counterpart at all.

use std::f64::consts::PI;
use std::time::Duration;

use rustypot::servo::feetech::sts3215::Sts3215Controller;

use crate::imu::{IMU_BLOCK_LEN, ImuData, SflpDecoder};
use crate::io::{
    Census, ImuStale, IoError, JointTargets, Result, RobotIo, Sensors, ServoIdentity, SlowSensors,
};
use crate::model::{JOINT_IDS, JOINT_NAMES, NUM_JOINTS};

/// The speed every servo on a built robot is set to, and the speed the bus opens at.
///
/// **1 Mbps: Feetech's factory rate.** Every HD-1910 ships at it, the bus IMU's firmware is
/// fixed at it, and the Radxa Zero 3W's UART produces it exactly — so nothing on the chain has
/// to be re-provisioned to a different rate, and a replacement servo answers as soon as it is
/// plugged in.
pub const BAUD_RATE: u32 = 1_000_000;

/// What a servo answers at before it is provisioned: Feetech's factory 1 Mbps.
///
/// The same rate as [`BAUD_RATE`] here, which is what lets [`FeetechIo::adopt_replacement`]
/// take a factory-fresh servo directly. Kept as its own name because they are independent
/// facts: a bus deliberately run at some other rate still has to refuse the adoption.
pub const FACTORY_BAUD_RATE: u32 = 1_000_000;

/// The register code for a bus speed, or `None` for a rate Feetech cannot be set to.
///
/// Address 6 holds this code, so the startup register check has to know it rather than
/// assuming 1 Mbps.
pub fn baud_code(baud: u32) -> Option<u8> {
    Some(match baud {
        1_000_000 => 0,
        500_000 => 1,
        250_000 => 2,
        128_000 => 3,
        115_200 => 4,
        76_800 => 5,
        57_600 => 6,
        38_400 => 7,
        19_200 => 8,
        14_400 => 9,
        9_600 => 10,
        4_800 => 11,
        _ => return None,
    })
}

/// What a servo answers with out of the box.
pub const FACTORY_ID: u8 = 1;

/// Start of the block read every tick: position, speed, load, voltage, temperature, status,
/// moving and current, contiguous from address 56.
const READ_ADDR: u8 = 56;
const READ_LEN: u8 = 15;

/// How the tick's block read crosses the bus: three groups of five, not one transaction.
///
/// **A fifteen-servo `sync_read` loses a frame to a collision.** Measured 2026-10-31 on a
/// healthy robot at this speed: 1.2–2.4% of rounds failed, every one of them on the same
/// servo, and the raw bytes showed the reason — the frame was intact except for its final
/// byte, the checksum, arriving with bit 7 raised. Replying in a different order moved which
/// servo it was, and no group of five failed once in 3000 rounds. So the servo is fine: while
/// one reply drives its last bit, the next one is already driving that same bit time.
///
/// Same groups, same bytes, one millisecond more: 8.4 ms per round as one transaction, 9.5 ms
/// as three (bench, 3000 rounds each), of a 20 ms tick. It reads in ID order within each leg
/// because that is what the bench measured; the state vector is still
/// [`crate::model::JOINT_IDS`], assembled below by ID.
const READ_GROUPS: [[u8; 5]; 3] = [
    [10, 11, 12, 13, 14], // right leg
    [20, 21, 22, 23, 24], // left leg
    [30, 31, 32, 33, 34], // neck, head, mouth
];

/// Start of the identity block: firmware version at 0–1, `END` at 2, model number at 3–4,
/// ID at 5, baud code at 6 — seven bytes covering everything a servo can say about itself.
const IDENTITY_ADDR: u8 = 0;
const IDENTITY_LEN: u8 = 7;

/// `goal_position`, the only register the tick writes.
const GOAL_ADDR: u8 = 42;

/// `torque_enable`. Writing [`GOAL_ADDR`] turns this on by itself, which is why a tick that
/// keeps writing goals keeps the robot stiff no matter how often torque is cut — see
/// [`FeetechIo::write`].
const TORQUE_ADDR: u8 = 40;

/// `running Kp`, the position loop's P as the drive uses it. `p_coefficient` (address 21) is
/// only the stored default the servo loads at power-up — writing that leaves the running loop
/// at whatever it booted with (32 on the HD-1910), which is a third of the stiffness the
/// policy was trained against.
const RUN_KP_ADDR: u8 = 50;

/// `torque_limit`, the RAM ceiling the drive honours, in 0.1 % units.
const TORQUE_LIMIT_ADDR: u8 = 48;

/// `max_temperature_limit`. The datasheet's factory value is 70 °C; anything above it lets a
/// servo cook before it protects itself.
const MAX_TEMP_ADDR: u8 = 13;
const DATASHEET_MAX_TEMP_C: u8 = 70;

/// `unloading_condition`, bit per fault source: 0 voltage, 1 magnetic encoder, 2 over-temp,
/// 3 over-current. All four are wanted — a servo that latches off on an encoder fault is a
/// robot that stops, which beats one that spins on a lying sensor.
const UNLOAD_ADDR: u8 = 19;
const REQUIRED_UNLOAD_BITS: u8 = 0b1111;

/// `protection_current`, the over-current threshold as loaded into `goal_current` at power-up,
/// in [`CURRENT_MA_PER_UNIT`] units.
const PROTECT_CURRENT_ADDR: u8 = 28;

/// HD-1910-C001 stall current at 7.4 V: 2.0 A ±10 %. A threshold at or above this can never
/// trip, which is how a stalled servo sits at full current until its gears are gone.
/// 2 000 mA / 6.5 mA per count = 307.7, rounded up.
const STALL_CURRENT_COUNTS: u16 = 308;

/// `phase`, which decides what one count of `present_speed` means.
const PHASE_ADDR: u8 = 18;

/// Phase bit 2: speeds count 50 steps/s each instead of one. The factory HD-1910 ships at
/// 52 (0b110100), so it is set, and the unit is 0.732 RPM rather than 0.0146.
const PHASE_SPEED_UNITS_50: u8 = 0x04;

/// Steps per second in one `present_speed` count when [`PHASE_SPEED_UNITS_50`] is set.
const SPEED_COUNTS_50: f64 = 50.0;

/// One count of `present_speed` in rad/s, at the one-step-per-count unit.
const RAD_PER_SEC_PER_COUNT: f64 = 2.0 * PI / 4096.0;

/// STS reports current in 6.5 mA units, sign in bit 15.
const CURRENT_MA_PER_UNIT: f64 = 6.5;

/// `present_voltage` counts 0.1 V each.
const VOLTS_PER_COUNT: f64 = 0.1;

/// A healthy fifteen-servo read completes well inside this. Bounding it means a missing servo
/// costs a hiccup rather than the serial driver's default.
const READ_TIMEOUT: Duration = Duration::from_millis(30);

/// Pause after an EEPROM write. The servo acknowledges before the cell is committed.
const EEPROM_SETTLE: Duration = Duration::from_millis(20);

/// Feetech reboots in about 800 ms and sends no status packet; a ping sooner than this reads a
/// servo that is merely still booting as one whose flash failed.
const REBOOT_SETTLE: Duration = Duration::from_millis(1000);

/// A source of orientation that is not on the servo bus.
///
/// `latest` must never block on the sensor: the control loop has 20 ms and a stalled I²C bus
/// may not spend it. A source with nothing fresh returns `None`, and the caller keeps the last
/// good value — the same contract the Dynamixel backend's `StaleImuTracker` gives.
pub trait ImuSource: Send {
    fn latest(&mut self) -> Option<ImuData>;
    fn stale(&self) -> ImuStale;
    fn ready(&self) -> bool;
}

/// A robot with no IMU at all. Reports not-ready so fall detection and the policy never
/// mistake a default orientation for a measurement.
#[derive(Debug, Default)]
pub struct NoImu;

impl ImuSource for NoImu {
    fn latest(&mut self) -> Option<ImuData> {
        None
    }
    fn stale(&self) -> ImuStale {
        ImuStale::default()
    }
    fn ready(&self) -> bool {
        false
    }
}

/// The IMU that rides the servo bus: `[bus.imu] source = "bus"`.
///
/// It answers as a servo — same address 56, same 15-byte block — so it is read with one more
/// `sync_read` per tick and every field the control loop needs comes back in that block. The
/// first 12 bytes are the ones the control loop decodes; the block's last three bytes (sample
/// counter, status, reserved) exist only to make it the same length as a servo's.
///
/// **The gyro scale is not universal.** The official `imu_to_dxl` block carries the chip's own
/// ±500 dps counts (57.14 per °/s). `DK_IMU2TTL` reports 16.4 per °/s: its firmware rescales
/// the same LSM6DSV16X (verified in the SDK binary — `raw × 287 / 1000`) to a legacy
/// convention. `lsb_per_dps` exists because getting this wrong does not fail loudly; it hands
/// the policy an angular velocity that is silently 3.5× off.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FeetechImu {
    /// The device ID the board answers at. 200 on every build seen so far.
    pub device_id: u8,
    /// Sensor→trunk mounting rotation, scalar-first `[w, x, y, z]`.
    pub mount: [f64; 4],
    /// Counts per degree/second the block carries.
    pub lsb_per_dps: f64,
}

impl Default for FeetechImu {
    fn default() -> Self {
        Self {
            device_id: crate::model::IMU_DXL_ID,
            mount: SflpDecoder::DEFAULT_MOUNT,
            lsb_per_dps: crate::imu::DEFAULT_LSB_PER_DPS,
        }
    }
}

/// State of the bus IMU between ticks: the decoder, the last good sample, and whether the
/// board is handing back the same block. Mirrors the Dynamixel backend's `StaleImuTracker`,
/// because the failure it exposes — a board that answered but stopped refreshing — is the
/// same one and is invisible without counting it.
struct BusImu {
    id: u8,
    decoder: SflpDecoder,
    last: ImuData,
    previous: Option<[u8; IMU_BLOCK_LEN]>,
    stale: ImuStale,
    /// Blocks that did not arrive or were the wrong length. Not fatal to the tick: this is a
    /// separate transaction from the servos, and dropping 20 ms of sensor data because the
    /// board missed one turnaround is worse than holding the last sample.
    failures: u64,
}

impl BusImu {
    fn new(cfg: &FeetechImu) -> Self {
        Self {
            id: cfg.device_id,
            decoder: SflpDecoder::with_gyro_scale(cfg.mount, cfg.lsb_per_dps),
            last: ImuData::default(),
            previous: None,
            stale: ImuStale::default(),
            failures: 0,
        }
    }

    fn observe<E: std::fmt::Display>(&mut self, read: std::result::Result<Vec<Vec<u8>>, E>) {
        let block = match read {
            Ok(blocks) if blocks.len() == 1 && blocks[0].len() >= IMU_BLOCK_LEN => {
                let mut raw = [0u8; IMU_BLOCK_LEN];
                raw.copy_from_slice(&blocks[0][..IMU_BLOCK_LEN]);
                raw
            }
            Ok(_) => {
                self.failures += 1;
                return;
            }
            Err(e) => {
                self.failures += 1;
                tracing::debug!(error = %e, id = self.id, "IMU block did not arrive");
                return;
            }
        };

        self.last = self.decoder.decode(&block);
        // A block identical to its predecessor is a board that answered with an old sample.
        // The official backend warns at 25 in a row; counting is enough here.
        if self.previous.replace(block) == Some(block) {
            self.stale.total = self.stale.total.saturating_add(1);
            self.stale.run = self.stale.run.saturating_add(1);
        } else {
            self.stale.run = 0;
        }
    }
}

/// The parts of `[bus.feetech]` this backend needs, kept free of `robotd-params` so the control
/// core does not depend on the daemon's configuration crate.
#[derive(Debug, Clone)]
pub struct FeetechConfig {
    /// Per-joint sign applied to position and velocity. `[−1; 15]` on a stock HD-1910 build.
    pub directions: [i8; NUM_JOINTS],
    /// Feetech's P is 0–254 and its units are not the XL330's kP. This scales one into the
    /// other; calibrate it on the bench rather than deriving it.
    pub p_scale: f64,
    /// Milliamps per `present_current` count.
    pub current_ma_per_unit: f64,
    /// How long to leave a rebooted servo alone.
    pub reboot_settle: Duration,
    /// Bus speed, which must be one of [`baud_code`]'s rates and must match the servos.
    pub baud_rate: u32,
    /// The IMU board riding the bus, when `[bus.imu] source = "bus"`. `None` means the
    /// orientation comes from an [`ImuSource`] instead — or from nowhere.
    pub imu: Option<FeetechImu>,
}

impl Default for FeetechConfig {
    fn default() -> Self {
        Self {
            directions: [-1; NUM_JOINTS],
            p_scale: 0.5,
            current_ma_per_unit: CURRENT_MA_PER_UNIT,
            reboot_settle: REBOOT_SETTLE,
            baud_rate: BAUD_RATE,
            imu: None,
        }
    }
}

pub struct FeetechIo {
    controller: Sts3215Controller,
    port: String,
    /// The speed the port was opened at, which is also the speed the servos must be at.
    baud: u32,
    /// `[bus.feetech] baud_rate` as the register at address 6 spells it.
    baud_code: u8,
    directions: [i8; NUM_JOINTS],
    p_scale: f64,
    current_ma_per_unit: f64,
    reboot_settle: Duration,
    imu: Box<dyn ImuSource>,
    /// The voltage and temperatures carried by the last tick's block.
    slow: Option<SlowSensors>,
    /// Last orientation an [`ImuSource`] produced. Held so a tick with no fresh sample
    /// reports the last measurement instead of an upright default.
    last_imu: ImuData,
    /// `status` per joint from the last block, for the journal and `robotctl`.
    status: [u8; NUM_JOINTS],
    /// `present_speed` counts → rad/s per joint, from each servo's phase register. See
    /// [`PHASE_SPEED_UNITS_50`]: getting this wrong does not fail loudly, it hands the policy
    /// a velocity that is 50 times too small while the joints move perfectly well.
    speed_scales: [f64; NUM_JOINTS],
    /// Whether each joint is driving. Written to only after [`Self::set_torque`] or the
    /// register check said so, because a goal position is itself a torque command here: one
    /// `relax` followed by the next tick's write put the robot straight back under power.
    torque_on: [bool; NUM_JOINTS],
    /// Blocks identical to their predecessor, counted by the IMU source's own sequence.
    stale_imu: ImuStale,
    /// `[bus.imu] source = "bus"`: the board that answers at `device_id`. `None` when the
    /// orientation comes from an [`ImuSource`] or from nowhere.
    bus_imu: Option<BusImu>,
}

impl FeetechIo {
    /// Open the bus at `config.baud_rate`. Every servo is assumed to be at that speed; a
    /// factory-fresh one is found by [`Self::adopt_replacement`] rather than by scanning
    /// speeds here.
    pub fn open(port: &str, config: FeetechConfig) -> Result<Self> {
        let baud_code = baud_code(config.baud_rate).ok_or_else(|| {
            IoError::Bus(format!(
                "{} baud is not one of the speeds a Feetech servo can be set to",
                config.baud_rate
            ))
        })?;
        let serial = serialport::new(port, config.baud_rate)
            .timeout(READ_TIMEOUT)
            .open()
            .map_err(|e| IoError::Port {
                path: port.to_owned(),
                source: std::io::Error::other(e),
            })?;
        let controller = Sts3215Controller::new()
            .with_protocol_v1()
            .with_serial_port(serial);
        Ok(Self {
            controller,
            port: port.to_owned(),
            baud: config.baud_rate,
            baud_code,
            directions: config.directions,
            p_scale: config.p_scale,
            current_ma_per_unit: config.current_ma_per_unit,
            reboot_settle: config.reboot_settle,
            imu: Box::new(NoImu),
            slow: None,
            last_imu: ImuData::default(),
            status: [0; NUM_JOINTS],
            speed_scales: [1.0; NUM_JOINTS],
            // Nothing is known about the servos until the register check reads them. Assuming
            // "off" here would leave a robot that came up standing under power unwritten to,
            // and it would sag; the check replaces this before the first tick.
            torque_on: [false; NUM_JOINTS],
            stale_imu: ImuStale::default(),
            bus_imu: config.imu.as_ref().map(BusImu::new),
        })
    }

    /// Install the orientation source. Called once, right after [`Self::open`].
    pub fn set_imu_source(&mut self, imu: Box<dyn ImuSource>) {
        self.imu = imu;
    }

    pub fn port(&self) -> &str {
        &self.port
    }

    /// The `status` byte of every joint from the last block. Bit 0 is supply voltage, bit 1 the
    /// magnetic encoder, bit 2 temperature, bit 3 current and bit 5 load — a servo that refuses
    /// to move usually says why here and nowhere else.
    pub fn status(&self) -> &[u8; NUM_JOINTS] {
        &self.status
    }

    /// Assert the registers the control loop depends on.
    ///
    /// Baud rate is corrected, because a servo at the wrong speed is a servo nobody can talk
    /// to. Mode and response level are only reported: changing the mode of fifteen servos from
    /// a startup check would turn a readable mistake into an unreadable robot, and a response
    /// level of 0 would make every later write time out. The END byte order at address 2 is
    /// asserted too — a big-endian servo decodes every position wrong.
    pub fn check_registers(&mut self) -> Result<usize> {
        let mut fixed = 0;
        for &id in &JOINT_IDS {
            fixed += self.check_registers_of(id)?;
        }
        let scaled = self.speed_scales.iter().filter(|s| **s > 1.0).count();
        if scaled > 0 {
            tracing::info!(
                joints = scaled,
                steps_per_count = SPEED_COUNTS_50,
                "servos report speed in 50-step units; velocity is scaled to match"
            );
        }
        Ok(fixed)
    }

    fn check_registers_of(&mut self, id: u8) -> Result<usize> {
        let mut fixed = 0;

        // Byte order. Address 2 is `END`; 0 is little-endian, which is what every register
        // table here assumes.
        let end = self
            .controller
            .read_raw_data(id, 2, 1)
            .map_err(|e| IoError::Bus(format!("read END on {id}: {e}")))?;
        if let Some(&byte) = end.first()
            && byte != 0
        {
            tracing::warn!(
                id,
                joint = JOINT_NAMES[joint_index(id).unwrap_or(0)],
                end = byte,
                "servo is big-endian; every position this backend decodes is wrong"
            );
        }

        let baud = self
            .controller
            .read_baudrate(id)
            .map_err(|e| IoError::Bus(format!("read baudrate on {id}: {e}")))?;
        if let Some(&got) = baud.first()
            && got != self.baud_code
        {
            tracing::warn!(
                id,
                got,
                want = self.baud_code,
                bps = self.baud,
                "correcting servo baud rate to the configured bus speed"
            );
            self.unlock(id)?;
            self.controller
                .write_baudrate(id, self.baud_code)
                .map_err(|e| IoError::Bus(format!("write baudrate on {id}: {e}")))?;
            std::thread::sleep(EEPROM_SETTLE);
            self.lock(id)?;
            fixed += 1;
        }

        let mode = self
            .controller
            .read_mode(id)
            .map_err(|e| IoError::Bus(format!("read mode on {id}: {e}")))?;
        if let Some(&got) = mode.first()
            && got != 4
        {
            tracing::warn!(
                id,
                got,
                want = 4,
                "servo is not in position mode; not changing it from here"
            );
        }

        let response = self
            .controller
            .read_response_status_level(id)
            .map_err(|e| IoError::Bus(format!("read response level on {id}: {e}")))?;
        if let Some(&got) = response.first()
            && got == 0
        {
            tracing::error!(
                id,
                "servo does not answer writes (response level 0); every write will time out"
            );
        }

        // The speed unit is the servo's, not this backend's. Bit 2 of `phase` makes one count
        // of `present_speed` 50 steps/s instead of one, and the HD-1910 ships with it set.
        // Read rather than assumed because the alternative — a policy fed a velocity 50 times
        // too small — looks like a gait that needs tuning and never gets better.
        let phase = self
            .controller
            .read_raw_data(id, PHASE_ADDR, 1)
            .map_err(|e| IoError::Bus(format!("read phase on {id}: {e}")))?;
        if let Some(&byte) = phase.first() {
            let scale = if byte & PHASE_SPEED_UNITS_50 != 0 {
                SPEED_COUNTS_50
            } else {
                1.0
            };
            let slot = joint_slot(id);
            self.speed_scales[slot] = scale;
            tracing::debug!(
                id,
                joint = JOINT_NAMES[slot],
                phase = byte,
                steps_per_count = scale,
                "servo speed unit"
            );
        }

        // Torque as the servo itself sees it, so a restart on a standing robot keeps writing
        // goals and a restart on a limp one does not silently power it.
        let torque = self
            .controller
            .read_raw_data(id, TORQUE_ADDR, 1)
            .map_err(|e| IoError::Bus(format!("read torque enable on {id}: {e}")))?;
        if let Some(&byte) = torque.first() {
            self.torque_on[joint_slot(id)] = byte != 0;
        }

        self.report_protection(id, joint_slot(id))?;
        Ok(fixed)
    }

    /// Read the protection and limit registers and say what they are set to.
    ///
    /// Reported, never corrected — same reasoning as the mode check. Until this existed the
    /// daemon logged `motor registers already correct` after reading six registers, while the
    /// ones that decide whether a servo survives a crash (`16`/`48` torque ceiling, `13` over-
    /// temperature, `19` unload conditions, `28` over-current) went unchecked. A robot whose
    /// torque ceiling had been left at 30 % looked exactly like a healthy one in the journal.
    ///
    /// Costs five reads per servo, once, at open. Not per tick.
    fn report_protection(&mut self, id: u8, slot: usize) -> Result<()> {
        let joint = JOINT_NAMES[slot];

        let limit = self
            .controller
            .read_raw_data(id, TORQUE_LIMIT_ADDR, 2)
            .map_err(|e| IoError::Bus(format!("read torque limit on {id}: {e}")))?;
        if let [lo, hi, ..] = limit[..] {
            let limit = u16::from_le_bytes([lo, hi]);
            if limit < 1000 {
                tracing::warn!(
                    id,
                    joint,
                    torque_limit_permille = limit,
                    percent = f64::from(limit) / 10.0,
                    "servo torque ceiling is derated; the policy is trained at 100%"
                );
            }
        }

        let max_temp = self
            .controller
            .read_raw_data(id, MAX_TEMP_ADDR, 1)
            .map_err(|e| IoError::Bus(format!("read max temperature on {id}: {e}")))?;
        if let Some(&max_temp) = max_temp.first()
            && max_temp > DATASHEET_MAX_TEMP_C
        {
            tracing::warn!(
                id,
                joint,
                max_temp_c = max_temp,
                datasheet = DATASHEET_MAX_TEMP_C,
                "servo over-temperature limit is above the datasheet's factory value"
            );
        }

        let conds = self
            .controller
            .read_raw_data(id, UNLOAD_ADDR, 1)
            .map_err(|e| IoError::Bus(format!("read unloading condition on {id}: {e}")))?;
        if let Some(&conds) = conds.first()
            && conds & REQUIRED_UNLOAD_BITS != REQUIRED_UNLOAD_BITS
        {
            tracing::warn!(
                id,
                joint,
                unloading_condition = conds,
                want = REQUIRED_UNLOAD_BITS,
                "a protection source is not latched off; a fault in it spins the motor instead"
            );
        }

        let protect = self
            .controller
            .read_raw_data(id, PROTECT_CURRENT_ADDR, 2)
            .map_err(|e| IoError::Bus(format!("read protection current on {id}: {e}")))?;
        if let [lo, hi, ..] = protect[..] {
            let counts = u16::from_le_bytes([lo, hi]);
            if counts > STALL_CURRENT_COUNTS {
                tracing::warn!(
                    id,
                    joint,
                    protect_current_a = f64::from(counts) * CURRENT_MA_PER_UNIT / 1000.0,
                    stall_current_a =
                        f64::from(STALL_CURRENT_COUNTS) * CURRENT_MA_PER_UNIT / 1000.0,
                    "over-current threshold is above this servo's stall current, so it cannot trip"
                );
            }
        }
        Ok(())
    }

    /// EEPROM writes are only committed with the lock open. The lock is itself in EEPROM, so
    /// opening it is a write; the point is that everything written between the two calls lands
    /// in RAM and does not wear the cell.
    fn unlock(&mut self, id: u8) -> Result<()> {
        self.controller
            .write_lock(id, false)
            .map_err(|e| IoError::Bus(format!("unlock {id}: {e}")))
    }

    fn lock(&mut self, id: u8) -> Result<()> {
        self.controller
            .write_lock(id, true)
            .map_err(|e| IoError::Bus(format!("lock {id}: {e}")))
    }

    /// The expected servo IDs that do not answer a ping, in [`JOINT_IDS`] order.
    pub fn missing_servos(&mut self) -> Result<Vec<u8>> {
        let mut missing = Vec::new();
        for &id in &JOINT_IDS {
            let answered = self
                .controller
                .ping(id)
                .map_err(|e| IoError::Bus(format!("ping {id}: {e}")))?;
            if !answered {
                missing.push(id);
            }
        }
        Ok(missing)
    }

    /// Whether the bus is complete: every servo, plus the IMU board when `[bus.imu]` puts one
    /// on it. `robotd` uses this to decide whether to keep retrying; answering `false` is what
    /// turns "the IMU board is not plugged in" into an explicit health reason instead of a
    /// policy that silently never starts.
    pub fn imu_answers(&mut self) -> Result<bool> {
        let Some(id) = self.bus_imu.as_ref().map(|imu| imu.id) else {
            return Ok(true);
        };
        self.controller
            .ping(id)
            .map_err(|e| IoError::Bus(format!("ping imu {id}: {e}")))
    }

    /// Flash a factory-fresh servo so it takes the place of the one that is missing.
    ///
    /// A new HD-1910 answers as ID 1 at [`FACTORY_BAUD_RATE`]. On this board that is the rate
    /// the bus already runs at, so a servo dropped onto the chain is adopted directly. A bus set
    /// to some other rate refuses instead: the adoption writes EEPROM, and a rename that cannot
    /// be followed by the register check leaves a servo nobody can address.
    ///
    /// Returns `Ok(false)` when nothing answers at the factory ID.
    pub fn adopt_replacement(&mut self, id: u8) -> Result<bool> {
        if self.baud != FACTORY_BAUD_RATE {
            return Err(IoError::Bus(format!(
                "adopting a replacement servo needs a {FACTORY_BAUD_RATE} baud bus (the factory \
                 speed); this bus runs at {} — set [bus.feetech] baud_rate = \
                 {FACTORY_BAUD_RATE} for this, or move the servo to {} with FD",
                self.baud, BAUD_RATE
            )));
        }
        let name = JOINT_IDS
            .iter()
            .position(|&j| j == id)
            .map(|i| JOINT_NAMES[i])
            .ok_or_else(|| IoError::Bus(format!("{id} is not a joint id")))?;

        let found = self
            .controller
            .ping(FACTORY_ID)
            .map_err(|e| IoError::Bus(format!("ping factory id {FACTORY_ID}: {e}")))?;
        if !found {
            return Ok(false);
        }

        tracing::warn!(id, joint = name, "adopting a factory-fresh servo");
        self.unlock(FACTORY_ID)?;
        self.controller
            .write_id(FACTORY_ID, id)
            .map_err(|e| IoError::Bus(format!("write id {id}: {e}")))?;
        std::thread::sleep(EEPROM_SETTLE);
        self.lock(id)?;
        std::thread::sleep(EEPROM_SETTLE);

        let fixed = self.check_registers_of(id)?;
        self.controller
            .reboot(id)
            .map_err(|e| IoError::Bus(format!("reboot {id}: {e}")))?;
        self.torque_on[joint_slot(id)] = false;
        std::thread::sleep(self.reboot_settle);

        let answered = self
            .controller
            .ping(id)
            .map_err(|e| IoError::Bus(format!("ping {id} after reboot: {e}")))?;
        if answered {
            tracing::warn!(
                id,
                joint = name,
                registers_fixed = fixed,
                "replacement servo adopted"
            );
        } else {
            tracing::error!(
                id,
                joint = name,
                "replacement servo did not answer after reboot"
            );
        }
        Ok(answered)
    }

    /// Present positions only, for adopting the pose the robot is already in at startup.
    pub fn present_positions(&mut self) -> Result<[f64; NUM_JOINTS]> {
        let blocks = self
            .controller
            .sync_read_raw_data(&JOINT_IDS, READ_ADDR, 2)
            .map_err(|e| IoError::Bus(format!("read present positions: {e}")))?;
        if blocks.len() != NUM_JOINTS {
            return Err(IoError::ShortRead {
                what: "present positions",
                expected: NUM_JOINTS,
                got: blocks.len(),
            });
        }
        let mut out = [0.0; NUM_JOINTS];
        for (joint, block) in blocks.iter().enumerate() {
            if block.len() != 2 {
                return Err(IoError::ShortRead {
                    what: "present position block",
                    expected: 2,
                    got: block.len(),
                });
            }
            let raw = i16::from_le_bytes([block[0], block[1]]);
            out[joint] = angle_from_raw(raw) * f64::from(self.directions[joint]);
        }
        Ok(out)
    }

    /// Torque on every servo, writing all of them whatever the earlier ones answered — the
    /// same reasoning as the Dynamixel backend: one dropped ack on the way to a power-off must
    /// not leave half the legs locked.
    pub fn set_torque(&mut self, on: bool) -> Result<()> {
        let mut failed = Vec::new();
        for &id in &JOINT_IDS {
            match self.controller.write_torque_enable(id, on) {
                Ok(()) => self.torque_on[joint_slot(id)] = on,
                Err(e) => failed.push(format!("torque {on} on {id}: {e}")),
            }
        }
        if failed.is_empty() {
            Ok(())
        } else {
            Err(IoError::Bus(failed.join("; ")))
        }
    }

    /// Ramp every joint from where it is now to `target`, linearly. Blocking, and only ever
    /// called by an explicit `init`.
    pub fn interpolate_to(
        &mut self,
        target: &[f64; NUM_JOINTS],
        duration: Duration,
        step: Duration,
    ) -> Result<()> {
        let start = self.present_positions()?;
        let steps = (duration.as_secs_f64() / step.as_secs_f64())
            .ceil()
            .max(1.0) as u32;
        for i in 1..=steps {
            let t = i as f64 / steps as f64;
            let mut next = [0.0; NUM_JOINTS];
            for j in 0..NUM_JOINTS {
                next[j] = start[j] + (target[j] - start[j]) * t;
            }
            self.write(&JointTargets::new(next))?;
            std::thread::sleep(step);
        }
        Ok(())
    }
}

fn joint_index(id: u8) -> Option<usize> {
    JOINT_IDS.iter().position(|&j| j == id)
}

/// `rad = 2π·raw/4096 − π`, ignoring the multi-turn sign bit.
///
/// The low 15 bits are a *multi-turn* count: a joint turned past one revolution reads
/// 4096 + n, and without the wrap that decodes a full turn away from where it actually is —
/// which the policy sees as a 2π position error and answers with a violent correction.
fn angle_from_raw(raw: i16) -> f64 {
    let counts = (raw as u16 & 0x7fff) % 4096;
    2.0 * PI * f64::from(counts) / 4096.0 - PI
}

/// The inverse, clamped to the servo's single-turn travel.
fn raw_from_angle(angle: f64) -> i16 {
    let counts = ((angle + PI) * 4096.0 / (2.0 * PI))
        .round()
        .clamp(0.0, 4095.0);
    counts as i16
}

/// Bit 15 is the sign on `present_speed` and `present_current`.
///
/// **Not** `present_load`: address 60 puts its sign in **bit 10**, not bit 15, and its
/// magnitude is 0.1 % rather than a raw count. `present_load` is inside the tick's block but
/// is not decoded today; whoever adds it must not route it through here.
fn sign15(raw: u16) -> i32 {
    if raw & 0x8000 != 0 {
        -i32::from(raw & 0x7fff)
    } else {
        i32::from(raw)
    }
}

/// Where a servo sits in the state vector: the index of its ID in [`JOINT_IDS`].
///
/// [`READ_GROUPS`] reads in leg order, which is not that order, so each block is filed by ID
/// rather than by the position it happened to arrive in.
fn joint_slot(id: u8) -> usize {
    joint_index(id).expect("READ_GROUPS holds only joint IDs")
}

struct Decoded {
    position: f64,
    velocity: f64,
    current_ma: f64,
    volts: f64,
    temp_c: f64,
    status: u8,
}

fn decode_block(
    block: &[u8],
    direction: i8,
    current_ma_per_unit: f64,
    speed_scale: f64,
) -> Decoded {
    let raw_position = i16::from_le_bytes([block[0], block[1]]);
    let raw_speed = u16::from_le_bytes([block[2], block[3]]);
    let raw_current = u16::from_le_bytes([block[13], block[14]]);
    Decoded {
        position: angle_from_raw(raw_position) * f64::from(direction),
        velocity: f64::from(sign15(raw_speed))
            * RAD_PER_SEC_PER_COUNT
            * speed_scale
            * f64::from(direction),
        current_ma: f64::from(sign15(raw_current).unsigned_abs()) * current_ma_per_unit,
        volts: f64::from(block[6]) * VOLTS_PER_COUNT,
        temp_c: f64::from(block[7]),
        status: block[9],
    }
}

impl RobotIo for FeetechIo {
    fn read(&mut self) -> Result<Sensors> {
        // The IMU answers to the same instruction as a servo, so it is one more `sync_read`
        // rather than a different kind of transaction. Deliberately its own group: the
        // fifteen-servo read already had to be split (see `READ_GROUPS`), and sixteen devices
        // in one turnaround was never measured on this wire.
        if let Some(id) = self.bus_imu.as_ref().map(|imu| imu.id) {
            let read = self
                .controller
                .sync_read_raw_data(&[id], READ_ADDR, READ_LEN);
            if let Some(imu) = self.bus_imu.as_mut() {
                imu.observe(read);
            }
        }

        let mut answers: [Option<Vec<u8>>; NUM_JOINTS] = Default::default();
        for group in READ_GROUPS {
            let blocks = self
                .controller
                .sync_read_raw_data(&group, READ_ADDR, READ_LEN)
                .map_err(|e| IoError::Bus(format!("servo sync_read @{READ_ADDR}: {e}")))?;
            if blocks.len() != group.len() {
                return Err(IoError::ShortRead {
                    what: "sync_read blocks",
                    expected: group.len(),
                    got: blocks.len(),
                });
            }
            for (id, block) in group.into_iter().zip(blocks) {
                answers[joint_slot(id)] = Some(block);
            }
        }

        let mut sensors = Sensors::default();
        let mut volts = Vec::with_capacity(NUM_JOINTS);
        let mut temps_c = [0.0; NUM_JOINTS];

        for (joint, answer) in answers.iter().enumerate() {
            let block = answer
                .as_deref()
                .expect("every group answers for its own joints");
            if block.len() != READ_LEN as usize {
                return Err(IoError::ShortRead {
                    what: "servo block",
                    expected: READ_LEN as usize,
                    got: block.len(),
                });
            }
            let decoded = decode_block(
                block,
                self.directions[joint],
                self.current_ma_per_unit,
                self.speed_scales[joint],
            );
            sensors.positions[joint] = decoded.position;
            sensors.velocities[joint] = decoded.velocity;
            sensors.currents_ma[joint] = decoded.current_ma;
            temps_c[joint] = decoded.temp_c;
            self.status[joint] = decoded.status;
            if decoded.volts > 0.0 {
                volts.push(decoded.volts);
            }
        }

        if !volts.is_empty() {
            self.slow = Some(SlowSensors {
                volts: volts.iter().sum::<f64>() / volts.len() as f64,
                temps_c,
            });
        }

        // Hold the last good sample rather than falling back to `ImuData::default()`: a
        // default is a robot standing perfectly upright, which is the one lie fall detection
        // must never be told. A gap reads as stillness; `imu_ready` is what says whether the
        // orientation was ever measured.
        if let Some(imu) = &self.bus_imu {
            sensors.imu = imu.last;
            // Failures count toward the stale total: a board that stopped answering and a
            // board repeating its last block are the same problem from the loop's side, and
            // `robot.health` is the only place either becomes visible after startup.
            self.stale_imu = ImuStale {
                total: imu.stale.total.saturating_add(imu.failures),
                run: imu.stale.run,
            };
        } else {
            if let Some(fresh) = self.imu.latest() {
                self.last_imu = fresh;
            }
            sensors.imu = self.last_imu;
            self.stale_imu = self.imu.stale();
        }
        Ok(sensors)
    }

    fn write(&mut self, targets: &JointTargets) -> Result<()> {
        // **A goal position is a torque command on these servos.** Writing one sets
        // `torque_enable` by itself (measured on the HD-1910 2026-11-01: `relax` reads back 0,
        // then a single sync_write @42 puts all fifteen back at 1), so a tick that keeps
        // writing goals makes `relax` a no-op and a limp robot impossible to move by hand.
        // Nobody needs a goal on a joint that is not driving, so it is not sent to one.
        let driving: Vec<usize> = (0..NUM_JOINTS).filter(|j| self.torque_on[*j]).collect();
        if driving.is_empty() {
            return Ok(());
        }
        let mut ids = Vec::with_capacity(driving.len());
        let mut data = Vec::with_capacity(driving.len());
        for joint in driving {
            let raw = raw_from_angle(targets.positions[joint] * f64::from(self.directions[joint]));
            ids.push(JOINT_IDS[joint]);
            data.push(raw.to_le_bytes().to_vec());
        }
        self.controller
            .sync_write_raw_data(&ids, GOAL_ADDR, &data)
            .map_err(|e| IoError::Bus(format!("sync_write goal positions: {e}")))
    }

    fn set_torque(&mut self, on: bool) -> Result<()> {
        FeetechIo::set_torque(self, on)
    }

    fn reboot(&mut self, id: u8) -> Result<()> {
        // No status packet before a reset is not a failure.
        self.controller
            .reboot(id)
            .map(|_| ())
            .map_err(|e| IoError::Bus(format!("reboot {id}: {e}")))?;
        // A rebooted servo comes back with torque off.
        self.torque_on[joint_slot(id)] = false;
        Ok(())
    }

    fn set_gain(&mut self, kp: u16) -> Result<()> {
        // Feetech's P is a byte with its own units. Scaling rather than passing `kp` through is
        // the whole reason `p_scale` exists; the bench decides its value.
        let p = (f64::from(kp) * self.p_scale).round().clamp(1.0, 254.0) as u8;
        for &id in &JOINT_IDS {
            // Locked, so this lands in RAM: walking, standing and going limp each write P, and
            // fifteen EEPROM cells per transition is how a servo wears out.
            self.lock(id)?;
            self.controller
                .write_p_coefficient(id, p)
                .map_err(|e| IoError::Bus(format!("p_coefficient {p} on {id}: {e}")))?;
            // And the register the loop actually runs on. Address 21 above is the stored
            // default, read once at power-up, so on its own this call changed nothing the
            // robot could feel — measured 2026-11-01: 21 read 100 while 50 read 32.
            self.controller
                .write_raw_data(id, RUN_KP_ADDR, vec![p])
                .map_err(|e| IoError::Bus(format!("running kp {p} on {id}: {e}")))?;
        }
        Ok(())
    }

    fn slow_sensors(&mut self) -> Result<SlowSensors> {
        // The block already carried both when the tick read it. Falling back to a read here
        // keeps a caller that asks before the first tick honest rather than inventing a pack.
        if let Some(slow) = self.slow {
            return Ok(slow);
        }
        let blocks = self
            .controller
            .sync_read_raw_data(&JOINT_IDS, 62, 2)
            .map_err(|e| IoError::Bus(format!("voltage+temperature sync_read: {e}")))?;
        if blocks.len() != NUM_JOINTS {
            return Err(IoError::ShortRead {
                what: "voltage+temperature blocks",
                expected: NUM_JOINTS,
                got: blocks.len(),
            });
        }
        let mut volts = Vec::with_capacity(NUM_JOINTS);
        let mut temps_c = [0.0; NUM_JOINTS];
        for (joint, block) in blocks.iter().enumerate() {
            if block.len() != 2 {
                return Err(IoError::ShortRead {
                    what: "voltage+temperature block",
                    expected: 2,
                    got: block.len(),
                });
            }
            let v = f64::from(block[0]) * VOLTS_PER_COUNT;
            if v > 0.0 {
                volts.push(v);
            }
            temps_c[joint] = f64::from(block[1]);
        }
        if volts.is_empty() {
            return Err(IoError::ShortRead {
                what: "input voltage",
                expected: NUM_JOINTS,
                got: 0,
            });
        }
        let slow = SlowSensors {
            volts: volts.iter().sum::<f64>() / volts.len() as f64,
            temps_c,
        };
        self.slow = Some(slow);
        Ok(slow)
    }

    fn imu_stale(&self) -> ImuStale {
        self.stale_imu
    }

    fn imu_ready(&self) -> bool {
        match &self.bus_imu {
            Some(imu) => imu.decoder.ready(),
            None => self.imu.ready(),
        }
    }

    /// Pings, on the same terms as the Dynamixel backend: every expected servo, plus the IMU
    /// board when one rides the bus. Costs a transaction and a timeout per silent device, so
    /// `robotd` asks about a run of failed ticks rather than on one.
    fn census(&mut self) -> Result<Option<Census>> {
        Ok(Some(Census {
            missing: self.missing_servos()?,
            imu_answers: self.imu_answers()?,
        }))
    }

    /// Model number and firmware version, in joint order.
    ///
    /// **Not the Dynamixel block's layout.** Register 0 holds the firmware version and 3–4 the
    /// model number, where an XL330 puts its model at 0 and its firmware at 6, so the two
    /// fields are picked out of the seven bytes by name rather than by shared offset. Read in
    /// [`READ_GROUPS`] legs for the same reason the tick's block is: fifteen replies back to
    /// back lose the last bit of one frame.
    fn servo_identity(&mut self) -> Result<Option<[ServoIdentity; NUM_JOINTS]>> {
        let mut ids = [ServoIdentity::default(); NUM_JOINTS];
        for group in READ_GROUPS {
            let blocks = self
                .controller
                .sync_read_raw_data(&group, IDENTITY_ADDR, IDENTITY_LEN)
                .map_err(|e| IoError::Bus(format!("model/firmware sync_read: {e}")))?;
            if blocks.len() != group.len() {
                return Err(IoError::ShortRead {
                    what: "identity blocks",
                    expected: group.len(),
                    got: blocks.len(),
                });
            }
            for (id, block) in group.into_iter().zip(&blocks) {
                if block.len() == IDENTITY_LEN as usize {
                    ids[joint_slot(id)] = ServoIdentity {
                        model: u16::from_le_bytes([block[3], block[4]]),
                        firmware: block[0],
                    };
                }
            }
        }
        Ok(Some(ids))
    }

    /// The last tick's `status` byte per joint, which costs nothing: it arrived inside the
    /// block the tick already read, so unlike the Dynamixel backend there is no transaction
    /// here at all.
    ///
    /// **The bits are not the Dynamixel ones.** An STS sets bit 0 for input voltage, 1 for the
    /// magnetic encoder, 2 for temperature, 3 for current and 5 for load where an XL330 sets
    /// voltage at 0, overheating at 2, encoder at 3, shock at 4 and overload at 5. Nothing
    /// downstream names the bits — the vet book counts trips between two readings — so the
    /// byte is reported as the servo writes it rather than translated into a layout it does
    /// not have; [`FeetechIo::status`] is the same value for whoever reads the journal.
    fn hardware_errors(&mut self) -> Result<Option<[u8; NUM_JOINTS]>> {
        Ok(Some(self.status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_servo_baud_rate_has_its_register_code() {
        // The register at address 6 holds a code, not a rate; the startup check compares
        // against it, so a wrong table silently "corrects" a healthy bus into silence.
        for (code, baud) in [
            (0u8, 1_000_000u32),
            (1, 500_000),
            (2, 250_000),
            (3, 128_000),
            (4, 115_200),
            (5, 76_800),
            (6, 57_600),
            (7, 38_400),
            (8, 19_200),
            (9, 14_400),
            (10, 9_600),
            (11, 4_800),
        ] {
            assert_eq!(baud_code(baud), Some(code), "{baud} bps");
        }
        assert_eq!(baud_code(1_500_000), None);
        assert_eq!(baud_code(0), None);
    }

    #[test]
    fn the_bus_runs_at_the_factory_rate() {
        // 1 Mbps is what every HD-1910 ships at and what the bus IMU's firmware is fixed to,
        // so the default must be that rate: anything else means a fresh servo says nothing
        // until it is re-provisioned.
        assert_eq!(FeetechConfig::default().baud_rate, BAUD_RATE);
        assert_eq!(BAUD_RATE, 1_000_000);
        assert_eq!(baud_code(BAUD_RATE), Some(0));
        assert_eq!(FACTORY_BAUD_RATE, BAUD_RATE);
        assert_eq!(baud_code(FACTORY_BAUD_RATE), Some(0));
    }

    #[test]
    fn position_round_trips_through_the_register() {
        for counts in [0u16, 1024, 2048, 3072, 4095] {
            let angle = angle_from_raw(counts as i16);
            assert_eq!(raw_from_angle(angle), counts as i16, "counts {counts}");
        }
    }

    #[test]
    fn half_turn_is_zero() {
        assert!(angle_from_raw(2048).abs() < 1e-12);
        assert_eq!(raw_from_angle(0.0), 2048);
    }

    #[test]
    fn direction_flips_position_and_velocity_together() {
        let mut block = [0u8; READ_LEN as usize];
        block[0..2].copy_from_slice(&3072i16.to_le_bytes());
        block[2..4].copy_from_slice(&100u16.to_le_bytes());
        let forward = decode_block(&block, 1, CURRENT_MA_PER_UNIT, 1.0);
        let backward = decode_block(&block, -1, CURRENT_MA_PER_UNIT, 1.0);
        assert!((forward.position + backward.position).abs() < 1e-12);
        assert!((forward.velocity + backward.velocity).abs() < 1e-12);
        // Current is magnitude, so direction must not touch it.
        assert_eq!(forward.current_ma, backward.current_ma);
    }

    /// Speed and current carry their sign in bit 15; position does not (single-turn mode).
    #[test]
    fn sign_bit_is_read_as_a_magnitude() {
        assert_eq!(sign15(0), 0);
        assert_eq!(sign15(100), 100);
        assert_eq!(sign15(0x8000 | 100), -100);
        assert_eq!(sign15(0xffff), -0x7fff);
    }

    #[test]
    fn block_offsets_match_the_register_map() {
        let mut block = [0u8; READ_LEN as usize];
        block[0..2].copy_from_slice(&2048i16.to_le_bytes()); // 56 present_position
        block[2..4].copy_from_slice(&0u16.to_le_bytes()); // 58 present_speed
        block[6] = 74; // 62 present_voltage → 7.4 V
        block[7] = 31; // 63 present_temperature
        block[9] = 0; // 65 status
        block[13..15].copy_from_slice(&200u16.to_le_bytes()); // 69 present_current
        let d = decode_block(&block, 1, CURRENT_MA_PER_UNIT, 1.0);
        assert!((d.volts - 7.4).abs() < 1e-12);
        assert_eq!(d.temp_c, 31.0);
        assert_eq!(d.status, 0);
        assert!((d.current_ma - 200.0 * CURRENT_MA_PER_UNIT).abs() < 1e-12);
    }

    /// The HD-1910 ships with phase 52, whose bit 2 makes a `present_speed` count worth 50
    /// steps/s. Decoded at the one-step unit, a joint moving 300°/s reads as 6°/s — the
    /// velocity block of the observation is then junk the policy cannot tell from noise, and
    /// the gait diverges instead of merely walking badly.
    #[test]
    fn the_fifty_step_unit_scales_velocity_and_leaves_the_rest_alone() {
        let mut block = [0u8; READ_LEN as usize];
        block[0..2].copy_from_slice(&2048i16.to_le_bytes());
        block[2..4].copy_from_slice(&100u16.to_le_bytes());
        let one = decode_block(&block, 1, CURRENT_MA_PER_UNIT, 1.0);
        let fifty = decode_block(&block, 1, CURRENT_MA_PER_UNIT, SPEED_COUNTS_50);
        assert!((fifty.velocity - 50.0 * one.velocity).abs() < 1e-12);
        assert_eq!(one.position, fifty.position);
        assert_eq!(one.current_ma, fifty.current_ma);
        // 100 counts at 50 steps/s each, 4096 steps a turn: ~4396°/s of raw count, i.e. the
        // unit is not a scale factor anyone would guess from a plausible-looking number.
        assert!((fifty.velocity * 180.0 / PI - 100.0 * 50.0 * 360.0 / 4096.0).abs() < 1e-9);
    }

    /// Phase bit 2 is what selects the unit, and the factory value has it set.
    #[test]
    fn phase_bit_two_selects_the_fifty_step_unit() {
        assert_eq!(
            0x34 & PHASE_SPEED_UNITS_50,
            PHASE_SPEED_UNITS_50,
            "phase 52"
        );
        assert_eq!(0x30 & PHASE_SPEED_UNITS_50, 0, "phase 48");
    }

    /// The protection thresholds the startup report judges against come from the datasheet;
    /// a wrong one would either cry wolf on a healthy robot or stay silent on a derated one.
    #[test]
    fn the_protection_limits_match_the_datasheet() {
        // 2.0 A stall, in 6.5 mA counts, rounded up.
        let stall_ma = f64::from(STALL_CURRENT_COUNTS) * CURRENT_MA_PER_UNIT;
        assert!(
            (2000.0..2100.0).contains(&stall_ma),
            "stall threshold is {stall_ma} mA"
        );
        assert_eq!(DATASHEET_MAX_TEMP_C, 70, "datasheet factory limit");
        // All four unload sources: voltage, encoder, over-temperature, over-current.
        assert_eq!(REQUIRED_UNLOAD_BITS, 0b1111);
        // The value measured on this robot before it was raised (13 = 0b1101) must be
        // reported as missing the encoder bit.
        assert_ne!(13 & REQUIRED_UNLOAD_BITS, REQUIRED_UNLOAD_BITS);
        // And the factory over-current threshold (500 counts = 3.25 A) must be reported as
        // unreachable, because it sits above this servo's stall current.
        assert!(500 > STALL_CURRENT_COUNTS, "500 counts is 3.25 A");
    }

    /// The register addresses the report reads are the ones in the memory table.
    #[test]
    fn the_protection_registers_are_the_documented_addresses() {
        assert_eq!(MAX_TEMP_ADDR, 13);
        assert_eq!(UNLOAD_ADDR, 19);
        assert_eq!(PROTECT_CURRENT_ADDR, 28);
        assert_eq!(TORQUE_LIMIT_ADDR, 48);
        assert_eq!(TORQUE_ADDR, 40);
        assert_eq!(RUN_KP_ADDR, 50);
    }

    /// `present_load` shares the tick's block but not the bit-15 sign convention `sign15`
    /// exists for; nothing decodes it today, and this pins the reason.
    #[test]
    fn load_is_not_on_the_bit_fifteen_convention() {
        let mut block = [0u8; READ_LEN as usize];
        block[4..6].copy_from_slice(&0x8400u16.to_le_bytes()); // load: sign in bit 10
        block[13..15].copy_from_slice(&0u16.to_le_bytes());
        let d = decode_block(&block, 1, CURRENT_MA_PER_UNIT, 50.0);
        assert_eq!(d.velocity, 0.0);
        assert_eq!(d.current_ma, 0.0);
    }

    /// A joint wound past one revolution reports 4096 + n. Measured on the robot 2026-11-01:
    /// right_hip_pitch sat at 4879, which is 783 — a horn 78° from centre, not one at 248°.
    #[test]
    fn positions_wound_past_a_revolution_wrap_instead_of_drifting_a_turn() {
        for counts in [4880u16, 4096, 8191] {
            let wrapped = ((counts - 4096) as i16, counts as i16);
            assert_eq!(
                angle_from_raw(wrapped.0),
                angle_from_raw(wrapped.1),
                "counts {counts}"
            );
        }
        // And the in-range positions are untouched by the wrap.
        for counts in [0u16, 783, 2048, 4095] {
            assert!(
                (angle_from_raw(counts as i16) - (2.0 * PI * f64::from(counts) / 4096.0 - PI))
                    .abs()
                    < 1e-12
            );
        }
    }

    /// The clamp is what stops a policy's out-of-travel target from wrapping to the far side of
    /// the servo.
    #[test]
    fn angles_outside_the_travel_clamp_rather_than_wrap() {
        assert_eq!(raw_from_angle(10.0), 4095);
        assert_eq!(raw_from_angle(-10.0), 0);
    }

    /// Every servo is read exactly once, and filed where the rest of the robot expects it.
    #[test]
    fn the_read_groups_cover_every_joint_exactly_once() {
        let mut seen: Vec<u8> = READ_GROUPS.iter().flatten().copied().collect();
        seen.sort_unstable();
        let mut expected = JOINT_IDS;
        expected.sort_unstable();
        assert_eq!(seen, expected.to_vec());

        for (index, id) in JOINT_IDS.iter().enumerate() {
            assert_eq!(joint_slot(*id), index);
        }
    }

    fn ok(block: Vec<u8>) -> std::result::Result<Vec<Vec<u8>>, String> {
        Ok(vec![block])
    }

    fn imu_block(gyro_counts: i16) -> Vec<u8> {
        let mut block = vec![0u8; READ_LEN as usize];
        block[0..2].copy_from_slice(&gyro_counts.to_le_bytes());
        // 0x3000 = 0.125 in binary16, a component a real quaternion can carry.
        block[6..8].copy_from_slice(&0x3000u16.to_le_bytes());
        block
    }

    /// The board answers with a servo's block shape, so the first 12 bytes are the sample and
    /// the last three are padding. Decoding must stop at 12 and must apply the *configured*
    /// scale — this is the `DK_IMU2TTL` case, whose block is 16.4 counts/(°/s).
    #[test]
    fn the_bus_imu_decodes_the_first_twelve_bytes_on_its_own_scale() {
        let cfg = FeetechImu {
            mount: crate::imu::OrientationFilter::IDENTITY,
            lsb_per_dps: 16.4,
            ..FeetechImu::default()
        };
        let mut imu = BusImu::new(&cfg);
        assert!(!imu.decoder.ready());

        // 164 counts at 16.4 counts/(°/s) is 10 °/s. The decoder needs 25 live quaternions
        // before it calls itself ready, and the median settles after three.
        for _ in 0..25 {
            imu.observe(ok(imu_block(164)));
        }
        let ten_dps_rad = 10.0 * PI / 180.0;
        assert!(
            (imu.last.gyro[0] - ten_dps_rad).abs() < 1e-3,
            "{:?}",
            imu.last
        );
        assert_eq!(imu.failures, 0);
        assert!(imu.decoder.ready(), "a live quaternion makes it ready");
    }

    /// A board that answered but handed back the same bytes is the failure the counter
    /// exists for: the read succeeded, and the data is dead.
    #[test]
    fn repeated_blocks_are_counted_as_stale() {
        let mut imu = BusImu::new(&FeetechImu::default());
        imu.observe(ok(imu_block(100)));
        assert_eq!(imu.stale.run, 0, "the first block is not stale");
        imu.observe(ok(imu_block(100)));
        imu.observe(ok(imu_block(100)));
        assert_eq!(imu.stale.run, 2);
        assert_eq!(imu.stale.total, 2);

        imu.observe(ok(imu_block(101)));
        assert_eq!(imu.stale.run, 0, "a fresh block ends the run");
        assert_eq!(imu.stale.total, 2, "the total is cumulative");
    }

    /// A short block is a wrong answer, not a sample: keeping the last good orientation beats
    /// decoding 14 bytes as if they were a quaternion.
    #[test]
    fn a_short_block_counts_as_a_failure_and_keeps_the_last_sample() {
        let mut imu = BusImu::new(&FeetechImu::default());
        imu.observe(ok(imu_block(100)));
        let last = imu.last;

        imu.observe(ok(vec![0u8; IMU_BLOCK_LEN - 1]));
        assert_eq!(imu.failures, 1);
        assert_eq!(imu.last, last);

        imu.observe(Err::<Vec<Vec<u8>>, _>("timeout".to_string()));
        assert_eq!(imu.failures, 2);
        assert_eq!(imu.last, last);
    }
}

//! The body IMU on a Feetech robot: an LSM6DSV16X on I²C, served as an [`ImuSource`].
//!
//! Same chip as the head ([`crate::head_imu`]) and the same bring-up, so this reuses that
//! module's register layer and FIFO parsing. What differs is what the sample is *for*: the
//! head publishes `proto::HeadImuFrame` for the camera's kinematics, while the body answers
//! `latest()/ready()/stale()` on the control loop's terms, in the trunk frame.
//!
//! **One thread, many handles.** The chip is not on the servo bus, so nothing about opening
//! the servos can say whether it answered — and the servo bus is opened again on every retry
//! of [`crate::open_bus_waiting`]'s loop. The thread therefore belongs to the process, not to
//! a `FeetechIo`: [`Lsm6dsv16x::spawn`] is called once and hands out [`Lsm6dsv16xHandle`]s,
//! which is what a backend installs. Spawning inside the open path would put a fresh thread
//! — and a fresh bring-up — behind a once-a-second retry loop that may never end.
//!
//! **Why a thread at all.** [`ImuSource::latest`] must not block: the loop has 20 ms and an
//! I²C transfer that stalls may not spend it. The FIFO batches at the chip's 60 Hz, which
//! cannot be changed independently (SFLP's rates are 15/30/60/120/240/480), so a 50 Hz loop
//! sees a fresh sample most ticks and a repeated one on the rest — the alternative was
//! inventing samples.
//!
//! **Not ready until the chip has fused something.** `ready()` comes from
//! [`OrientationFilter`]'s sample count, not from "the thread started": a robot judged on a
//! default orientation is exactly the failure `NoImu` exists to prevent.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use duck_control::bus_feetech::ImuSource;
use duck_control::imu::{ImuData, OrientationFilter};
use duck_control::io::ImuStale;

/// How often the FIFO is drained. Four records per wakeup at the chip's 60 Hz batch rate.
const WAKE_HZ: u32 = 30;

const RETRY_MIN: Duration = Duration::from_millis(500);
const RETRY_MAX: Duration = Duration::from_secs(30);

/// Log one waiting line, then one every this many attempts — about one per five minutes once
/// the backoff has capped. A robot left switched on without its IMU must not fill the journal.
const LOG_EVERY: u32 = 10;

/// What the reader thread and every handle share.
#[derive(Default)]
struct Shared {
    /// Fresh sample waiting for [`ImuSource::latest`], consumed by taking it.
    fresh: Mutex<Option<ImuData>>,
    /// Stale wakes since startup, and the current unbroken run of them.
    total: AtomicU64,
    run: AtomicU64,
    /// Whether the chip has demonstrably fused output.
    ready: AtomicBool,
    stop: AtomicBool,
}

/// A live view of the body IMU's own health, for `robot.health`.
///
/// The reader thread already maintains these three numbers for [`ImuSource`]; this exposes the
/// same ones to a thread that must not borrow the source. That matters because `robot.health` is
/// answered on the IPC side, and the only other copy — the one the control loop publishes once a
/// second — does not exist until the servo bus answers. On a bench with the servos unplugged that
/// is forever, and `health` used to say "imu not ready" about a sensor that was fusing happily.
#[derive(Clone)]
pub struct BodyImuHealth {
    shared: Arc<Shared>,
}

impl BodyImuHealth {
    /// Whether the chip has demonstrably fused output, right now.
    pub fn ready(&self) -> bool {
        self.shared.ready.load(Ordering::Relaxed)
    }

    /// Wakes that produced nothing fresh, since the thread started.
    pub fn stale_blocks(&self) -> u64 {
        self.shared.total.load(Ordering::Relaxed)
    }

    /// Stale wakes in an unbroken run, which is the number that means "it has stopped".
    pub fn consecutive_stale_blocks(&self) -> u64 {
        self.shared.run.load(Ordering::Relaxed)
    }
}

/// Owns the reader thread and keeps it alive. Dropping it stops the thread.
pub struct Lsm6dsv16x {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    label: String,
}

/// What a backend installs. Cheap to clone-by-reference and safe to outlive either side,
/// because the thread lives as long as the [`Lsm6dsv16x`] that started it.
pub struct Lsm6dsv16xHandle {
    shared: Arc<Shared>,
}

impl Lsm6dsv16x {
    /// Start draining the chip at `bus`/`address`. Never fails: with the chip absent the
    /// thread keeps retrying with backoff and reports not-ready, which is what health shows.
    pub fn spawn(bus: &str, address: u16, mount: [f64; 4]) -> Self {
        let shared = Arc::new(Shared::default());
        let label = format!("{bus} {address:#04x}");

        let thread = {
            let shared = Arc::clone(&shared);
            let bus = bus.to_owned();
            let label = label.clone();
            std::thread::Builder::new()
                .name("body-imu".to_owned())
                .spawn(move || reader(&bus, address, mount, &label, &shared))
                .ok()
        };

        Self {
            shared,
            thread,
            label,
        }
    }

    /// A handle to this source, for whichever backend opens next.
    pub fn handle(&self) -> Lsm6dsv16xHandle {
        Lsm6dsv16xHandle {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Where the chip was configured to be, for logs and `robotctl`.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// A handle to this source's own health, for whoever answers `robot.health`.
    pub fn health(&self) -> BodyImuHealth {
        BodyImuHealth {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl Drop for Lsm6dsv16x {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl ImuSource for Lsm6dsv16xHandle {
    fn latest(&mut self) -> Option<ImuData> {
        self.shared
            .fresh
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
    }

    fn stale(&self) -> ImuStale {
        ImuStale {
            total: self.shared.total.load(Ordering::Relaxed),
            run: self.shared.run.load(Ordering::Relaxed),
        }
    }

    fn ready(&self) -> bool {
        self.shared.ready.load(Ordering::Relaxed)
    }
}

fn sleep_unless_stopped(d: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + d;
    loop {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(Duration::from_millis(10)));
    }
}

#[cfg(target_os = "linux")]
fn reader(bus: &str, address: u16, mount: [f64; 4], label: &str, shared: &Shared) {
    use crate::head_imu::{
        Chip, FIFO_DATA_OUT_TAG, FIFO_STATUS1, MAX_WORDS, RECORD, WHO_AM_I, WHO_AM_I_VALUE,
        decode_raw,
    };

    let period = Duration::from_secs_f64(1.0 / f64::from(WAKE_HZ));
    let mut backoff = RETRY_MIN;
    let mut burst = vec![0u8; MAX_WORDS * RECORD];
    let mut attempts = 0u32;

    while !shared.stop.load(Ordering::Acquire) {
        attempts += 1;
        let loud = attempts == 1 || attempts.is_multiple_of(LOG_EVERY);

        let mut chip = match Chip::open(bus, address) {
            Ok(chip) => chip,
            Err(e) => {
                if loud {
                    tracing::warn!(
                        at = label,
                        attempt = attempts,
                        error = %e,
                        "body IMU: cannot open the adapter; will retry"
                    );
                }
                sleep_unless_stopped(backoff, &shared.stop);
                backoff = (backoff * 2).min(RETRY_MAX);
                continue;
            }
        };

        // Identify the chip before writing anything to it. An unplugged sensor and a
        // different chip that happens to decode at this address are the same silent failure
        // otherwise, and this is the only place that can tell them apart.
        match chip.read1(WHO_AM_I) {
            Err(e) => {
                if loud {
                    tracing::warn!(
                        at = label,
                        attempt = attempts,
                        error = %e,
                        "body IMU: nothing answered; is the sensor fitted and powered?"
                    );
                }
                sleep_unless_stopped(backoff, &shared.stop);
                backoff = (backoff * 2).min(RETRY_MAX);
                continue;
            }
            Ok(who) if who != WHO_AM_I_VALUE => {
                if loud {
                    tracing::warn!(
                        at = label,
                        attempt = attempts,
                        who_am_i = format_args!("{who:#04x}"),
                        expected = format_args!("{WHO_AM_I_VALUE:#04x}"),
                        "body IMU: something answered, but it is not an LSM6DSV16X"
                    );
                }
                sleep_unless_stopped(backoff, &shared.stop);
                backoff = (backoff * 2).min(RETRY_MAX);
                continue;
            }
            Ok(_) => {}
        }

        if let Err(e) = chip.bring_up() {
            if loud {
                tracing::warn!(
                    at = label,
                    attempt = attempts,
                    error = %e,
                    "body IMU: bring-up failed; will retry"
                );
            }
            sleep_unless_stopped(backoff, &shared.stop);
            backoff = (backoff * 2).min(RETRY_MAX);
            continue;
        }
        tracing::info!(
            at = label,
            wake_hz = WAKE_HZ,
            "body IMU found: LSM6DSV16X, fused on the chip"
        );
        backoff = RETRY_MIN;

        let mut filter = OrientationFilter::new(mount);
        let mut last = ([0.0f32; 3], [0.0f32; 3]);

        while !shared.stop.load(Ordering::Acquire) {
            let tick = Instant::now();

            let mut level = [0u8; 2];
            if let Err(e) = chip.read(FIFO_STATUS1, &mut level) {
                tracing::warn!(at = label, error = %e, "body IMU: FIFO status failed; reopening");
                break;
            }
            let words =
                (usize::from(level[0]) | (usize::from(level[1] & 0x01) << 8)).min(MAX_WORDS);

            let mut fresh = None;
            if words > 0 {
                let bytes = &mut burst[..words * RECORD];
                if let Err(e) = chip.read(FIFO_DATA_OUT_TAG, bytes) {
                    tracing::warn!(at = label, error = %e, "body IMU: FIFO read failed; reopening");
                    break;
                }
                // Only the newest sample is useful: the loop runs at 50 Hz and older ones
                // would be latency, not information.
                if let Some(sample) = decode_raw(bytes, &mut last).pop() {
                    let quat = sample.quat.map(f64::from);
                    let gyro = sample.gyro.map(f64::from);
                    fresh = Some(filter.update(gyro, Some(quat)));
                }
            }

            match fresh {
                Some(data) => {
                    if let Ok(mut slot) = shared.fresh.lock() {
                        *slot = Some(data);
                    }
                    shared.run.store(0, Ordering::Relaxed);
                    shared.ready.store(filter.ready(), Ordering::Relaxed);
                }
                None => {
                    shared.total.fetch_add(1, Ordering::Relaxed);
                    shared.run.fetch_add(1, Ordering::Relaxed);
                }
            }

            let elapsed = tick.elapsed();
            if elapsed < period {
                sleep_unless_stopped(period - elapsed, &shared.stop);
            }
        }
        shared.ready.store(false, Ordering::Relaxed);
    }
}

/// Off Linux there is no I²C bus; stay not-ready rather than pretend.
#[cfg(not(target_os = "linux"))]
fn reader(_bus: &str, _address: u16, _mount: [f64; 4], label: &str, _shared: &Shared) {
    tracing::warn!(at = label, "body IMU: an I2C bus exists only on Linux");
}

#[cfg(test)]
impl BodyImuHealth {
    /// A handle over a `Shared` with these numbers already in it, so `robotd`'s health test
    /// does not need an I2C chip to ask "is a ready IMU reported as ready".
    pub fn stub(ready: bool, stale_blocks: u64, run: u64) -> Self {
        let shared = Arc::new(Shared::default());
        shared.ready.store(ready, Ordering::Relaxed);
        shared.total.store(stale_blocks, Ordering::Relaxed);
        shared.run.store(run, Ordering::Relaxed);
        Self { shared }
    }
}

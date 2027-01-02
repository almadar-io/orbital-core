//! Wall-clock helper portable to `wasm32-unknown-unknown`.
//!
//! `std::time::SystemTime::now()` and `chrono::Utc::now()` panic (`unimplemented!`) on
//! bare `wasm32-unknown-unknown`, which is what the egui-via-wasm renderer compiles to.
//! Native keeps the existing `SystemTime`/`chrono` behavior; wasm reads the clock via
//! `js_sys::Date`. One convergence point so every operator/state-machine timestamp stays
//! in sync across both execution paths.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

/// Milliseconds since the Unix epoch.
#[cfg(target_arch = "wasm32")]
pub fn now_millis() -> i64 {
    js_sys::Date::now() as i64
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
static INSTALLED_CLOCK: std::sync::OnceLock<fn() -> i64> = std::sync::OnceLock::new();

/// A clock that replaces the OS clock for the whole process, installed once before the kernel reads time: a harness that
/// runs two kernels side by side gives both the same `@now`. Without one, the OS clock is read.
/// Nanoseconds on the process's monotonic clock, from its first reading: `os/clock-monotonic` and the cost meter
/// read the same clock.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
#[allow(clippy::disallowed_methods)]
pub fn monotonic_ns() -> u64 {
    static ORIGIN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let origin = *ORIGIN.get_or_init(std::time::Instant::now);
    u64::try_from(origin.elapsed().as_nanos()).expect("a process runs fewer than 584 years")
}

/// A reading of the monotonic clock: `std`'s on native, `web_time`'s on wasm32, where `std::time::Instant::now` traps.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub type Instant = std::time::Instant;
#[cfg(target_arch = "wasm32")]
pub type Instant = web_time::Instant;

/// The one read of [`Instant`] kernel code makes; the core crates' clippy configs refuse every other (G-ORBITAL-CORE-311).
#[cfg(any(feature = "std", target_arch = "wasm32"))]
#[allow(clippy::disallowed_methods)]
pub fn instant_now() -> Instant {
    Instant::now()
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub fn install_clock(clock: fn() -> i64) {
    assert!(INSTALLED_CLOCK.set(clock).is_ok(), "the clock is installed once");
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
#[allow(clippy::disallowed_methods)]
pub fn now_millis() -> i64 {
    match INSTALLED_CLOCK.get() {
        Some(clock) => clock(),
        None => std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0),
    }
}

#[cfg(all(not(feature = "std"), not(target_arch = "wasm32")))]
static HOST_CLOCK: crate::sync::OnceLock<fn() -> i64> = crate::sync::OnceLock::new();

/// A bare-metal host's wall clock in Unix milliseconds, installed once at boot; there is no OS clock to read.
#[cfg(all(not(feature = "std"), not(target_arch = "wasm32")))]
pub fn install_clock(clock: fn() -> i64) {
    assert!(HOST_CLOCK.set(clock).is_ok(), "the host clock is installed once");
}

#[cfg(all(not(feature = "std"), not(target_arch = "wasm32")))]
pub fn now_millis() -> i64 {
    HOST_CLOCK.get().expect("the host installs its clock (time_util::install_clock) before the kernel reads time")()
}

/// The host's own UTC offset in minutes east at instant `ms`, daylight saving included: the zone the device runs in,
/// read from the browser or the OS, never a zone database. A bare-metal host has no zone: UTC.
#[cfg(target_arch = "wasm32")]
pub fn local_offset_minutes(ms: i64) -> i32 {
    crate::machine_facts::note_taken();
    let at = js_sys::Date::new_0();
    at.set_time(ms as f64);
    -(at.get_timezone_offset() as i32)
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub fn local_offset_minutes(ms: i64) -> i32 {
    use chrono::{Offset, TimeZone};
    crate::machine_facts::note_taken();
    chrono::Local
        .timestamp_millis_opt(ms)
        .single()
        .map_or(0, |at| at.offset().fix().local_minus_utc() / 60)
}

#[cfg(all(not(feature = "std"), not(target_arch = "wasm32")))]
pub fn local_offset_minutes(_ms: i64) -> i32 {
    0
}

/// Milliseconds since the Unix epoch, as `f64` (the shape the time operators want).
pub fn now_millis_f64() -> f64 {
    now_millis() as f64
}

/// Current time as an RFC3339 / ISO-8601 string (metadata stamps; the `@now`
/// binding is `now_millis_f64` — ms-epoch on every execution surface).
#[cfg(target_arch = "wasm32")]
pub fn now_rfc3339() -> String {
    js_sys::Date::new_0()
        .to_iso_string()
        .as_string()
        .unwrap_or_default()
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub fn now_rfc3339() -> String {
    match INSTALLED_CLOCK.get() {
        Some(clock) => chrono::DateTime::from_timestamp_millis(clock()).map(|at| at.to_rfc3339()).unwrap_or_default(),
        None => chrono::Utc::now().to_rfc3339(),
    }
}

#[cfg(all(not(feature = "std"), not(target_arch = "wasm32")))]
pub fn now_rfc3339() -> String {
    chrono::DateTime::from_timestamp_millis(now_millis())
        .expect("the host clock answers a representable instant")
        .to_rfc3339()
}

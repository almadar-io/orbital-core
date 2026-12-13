//! ISO-8601 text for epoch milliseconds.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

/// `Date.prototype.toISOString` for epoch milliseconds.
pub fn iso_from_ms(ms: f64) -> String {
    let mut text = String::new();
    let _ = write_iso(ms, &mut text);
    text
}

/// [`iso_from_ms`] written to `out`.
pub fn write_iso(ms: f64, out: &mut impl core::fmt::Write) -> core::fmt::Result {
    let ms = ms as i64;
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (y, m, d) = civil_from_days(days);
    write!(
        out,
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600_000,
        (rem / 60_000) % 60,
        (rem / 1000) % 60,
        rem % 1000
    )
}

/// Whether `text` is already [`iso_from_ms`]`(ms)`, compared without building the text.
pub fn renders_as_iso(ms: f64, text: &str) -> bool {
    struct Against<'t>(&'t [u8]);
    impl core::fmt::Write for Against<'_> {
        fn write_str(&mut self, part: &str) -> core::fmt::Result {
            let rest = self.0.strip_prefix(part.as_bytes()).ok_or(core::fmt::Error)?;
            self.0 = rest;
            Ok(())
        }
    }
    let mut against = Against(text.as_bytes());
    write_iso(ms, &mut against).is_ok() && against.0.is_empty()
}

/// `YYYY-MM-DD` for epoch milliseconds.
pub fn date_from_ms(ms: f64) -> String {
    let (y, m, d) = civil_from_days((ms as i64).div_euclid(86_400_000));
    format!("{y:04}-{m:02}-{d:02}")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_iso_like_date_to_iso_string() {
        assert_eq!(iso_from_ms(0.0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_from_ms(1_780_272_000_000.0), "2026-06-01T00:00:00.000Z");
        assert_eq!(iso_from_ms(951_782_400_123.0), "2000-02-29T00:00:00.123Z");
    }
}

//! Core SQL value types, exact arithmetic, ISO-8601 temporal parsing, UUIDv7,
//! canonical JSONB, validated vectors, casting, and three-valued boolean logic.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::str::FromStr;

use scrudb_common::{DbError, ErrorKind, Result, SqlState};

use crate::catalog::ColumnType;

/// Maximum supported decimal scale for [`Numeric`].
pub const MAX_NUMERIC_SCALE: u8 = 38;

/// Microseconds per second.
const MICROS_PER_SEC: i64 = 1_000_000;
/// Microseconds per minute.
const MICROS_PER_MIN: i64 = 60 * MICROS_PER_SEC;
/// Microseconds per hour.
const MICROS_PER_HOUR: i64 = 60 * MICROS_PER_MIN;
/// Microseconds per day.
const MICROS_PER_DAY: i64 = 24 * MICROS_PER_HOUR;

fn invalid_input(msg: impl Into<String>) -> DbError {
    DbError::new(ErrorKind::InvalidInput, msg)
}

fn division_by_zero(msg: impl Into<String>) -> DbError {
    DbError::new(ErrorKind::InvalidInput, msg).with_sql_state(SqlState::DIVISION_BY_ZERO)
}

fn data_exception(msg: impl Into<String>) -> DbError {
    DbError::new(ErrorKind::InvalidInput, msg).with_sql_state(SqlState::DATA_EXCEPTION)
}

fn pow10_i128(exp: u8) -> Option<i128> {
    10_i128.checked_pow(u32::from(exp))
}

// ============================================================================
// Numeric (exact fixed-scale decimal)
// ============================================================================

/// Exact fixed-scale base-10 decimal represented as `mantissa * 10^(-scale)`.
#[derive(Clone, Copy, Debug)]
pub struct Numeric {
    mantissa: i128,
    scale: u8,
}

impl Numeric {
    /// Creates a new [`Numeric`] with the given mantissa and fractional scale.
    pub fn new(mantissa: i128, scale: u8) -> Result<Self> {
        if scale > MAX_NUMERIC_SCALE {
            return Err(data_exception(format!(
                "numeric scale {scale} exceeds maximum {MAX_NUMERIC_SCALE}"
            )));
        }
        Ok(Self { mantissa, scale })
    }

    /// Returns `0` at the specified scale.
    pub fn zero(scale: u8) -> Result<Self> {
        Self::new(0, scale)
    }

    /// Creates an exact integer [`Numeric`] with scale 0.
    pub fn from_i64(value: i64) -> Self {
        Self {
            mantissa: i128::from(value),
            scale: 0,
        }
    }

    /// Creates an exact integer [`Numeric`] with scale 0.
    pub fn from_i128(value: i128) -> Self {
        Self {
            mantissa: value,
            scale: 0,
        }
    }

    /// Returns the unscaled integer mantissa.
    pub const fn mantissa(self) -> i128 {
        self.mantissa
    }

    /// Returns the fractional digit count (scale).
    pub const fn scale(self) -> u8 {
        self.scale
    }

    /// Returns `true` if the value is zero.
    pub const fn is_zero(self) -> bool {
        self.mantissa == 0
    }

    /// Returns `true` if the value is strictly negative.
    pub const fn is_negative(self) -> bool {
        self.mantissa < 0
    }

    /// Returns the absolute value.
    pub fn abs(self) -> Result<Self> {
        let m = self
            .mantissa
            .checked_abs()
            .ok_or_else(|| data_exception("numeric overflow in abs"))?;
        Ok(Self {
            mantissa: m,
            scale: self.scale,
        })
    }

    /// Returns the negated value.
    pub fn checked_neg(self) -> Result<Self> {
        let m = self
            .mantissa
            .checked_neg()
            .ok_or_else(|| data_exception("numeric overflow in negation"))?;
        Ok(Self {
            mantissa: m,
            scale: self.scale,
        })
    }

    /// Strips trailing fractional zeros while keeping the value exact.
    pub fn normalize(mut self) -> Self {
        if self.mantissa == 0 {
            self.scale = 0;
            return self;
        }
        while self.scale > 0 && self.mantissa % 10 == 0 {
            self.mantissa /= 10;
            self.scale -= 1;
        }
        self
    }

    /// Converts this value to `new_scale`, rounding half away from zero if shrinking.
    pub fn rescale(self, new_scale: u8) -> Result<Self> {
        if new_scale > MAX_NUMERIC_SCALE {
            return Err(data_exception(format!(
                "numeric scale {new_scale} exceeds maximum {MAX_NUMERIC_SCALE}"
            )));
        }
        match new_scale.cmp(&self.scale) {
            Ordering::Equal => Ok(self),
            Ordering::Greater => {
                let diff = new_scale - self.scale;
                let factor = pow10_i128(diff)
                    .ok_or_else(|| data_exception("numeric overflow while scaling up"))?;
                let m = self
                    .mantissa
                    .checked_mul(factor)
                    .ok_or_else(|| data_exception("numeric overflow while scaling up"))?;
                Ok(Self {
                    mantissa: m,
                    scale: new_scale,
                })
            }
            Ordering::Less => {
                let diff = self.scale - new_scale;
                let divisor = pow10_i128(diff).unwrap_or(i128::MAX);
                if diff >= 39 {
                    return Ok(Self {
                        mantissa: 0,
                        scale: new_scale,
                    });
                }
                let q = self.mantissa / divisor;
                let r = self.mantissa % divisor;
                let half = divisor / 2;
                let adjusted = if r.unsigned_abs() >= half as u128 {
                    if self.mantissa >= 0 { q + 1 } else { q - 1 }
                } else {
                    q
                };
                Ok(Self {
                    mantissa: adjusted,
                    scale: new_scale,
                })
            }
        }
    }

    /// Parses a decimal string (optional sign, fractional digits, and scientific exponent).
    pub fn parse(input: &str) -> Result<Self> {
        input.parse()
    }

    /// Adds two exact decimals, returning a result at `max(self.scale, rhs.scale)`.
    pub fn checked_add(self, rhs: Self) -> Result<Self> {
        let target_scale = self.scale.max(rhs.scale);
        let a = self.rescale(target_scale)?;
        let b = rhs.rescale(target_scale)?;
        let m = a
            .mantissa
            .checked_add(b.mantissa)
            .ok_or_else(|| data_exception("numeric overflow in addition"))?;
        Ok(Self {
            mantissa: m,
            scale: target_scale,
        })
    }

    /// Subtracts `rhs` from `self`, returning a result at `max(self.scale, rhs.scale)`.
    pub fn checked_sub(self, rhs: Self) -> Result<Self> {
        let target_scale = self.scale.max(rhs.scale);
        let a = self.rescale(target_scale)?;
        let b = rhs.rescale(target_scale)?;
        let m = a
            .mantissa
            .checked_sub(b.mantissa)
            .ok_or_else(|| data_exception("numeric overflow in subtraction"))?;
        Ok(Self {
            mantissa: m,
            scale: target_scale,
        })
    }

    /// Multiplies two exact decimals, preserving combined scale `self.scale + rhs.scale`.
    pub fn checked_mul(self, rhs: Self) -> Result<Self> {
        let combined_scale = self.scale.saturating_add(rhs.scale);
        let m = self
            .mantissa
            .checked_mul(rhs.mantissa)
            .ok_or_else(|| data_exception("numeric overflow in multiplication"))?;
        if combined_scale > MAX_NUMERIC_SCALE {
            return Err(data_exception(format!(
                "numeric scale {combined_scale} exceeds maximum {MAX_NUMERIC_SCALE}"
            )));
        }
        Ok(Self {
            mantissa: m,
            scale: combined_scale,
        })
    }

    /// Divides `self` by `rhs` returning a decimal rounded half-away-from-zero to `result_scale`.
    pub fn checked_div(self, rhs: Self, result_scale: u8) -> Result<Self> {
        if rhs.mantissa == 0 {
            return Err(division_by_zero("division by zero"));
        }
        if result_scale > MAX_NUMERIC_SCALE {
            return Err(data_exception(format!(
                "numeric scale {result_scale} exceeds maximum {MAX_NUMERIC_SCALE}"
            )));
        }
        // result = (self.m / 10^self.s) / (rhs.m / 10^rhs.s) * 10^result_scale
        //        = self.m * 10^(result_scale + rhs.s - self.s) / rhs.m
        let shift = i32::from(result_scale) + i32::from(rhs.scale) - i32::from(self.scale);
        let (num, den) = if shift >= 0 {
            let factor = pow10_i128(shift as u8)
                .ok_or_else(|| data_exception("numeric overflow in division scaling"))?;
            let n = self
                .mantissa
                .checked_mul(factor)
                .ok_or_else(|| data_exception("numeric overflow in division"))?;
            (n, rhs.mantissa)
        } else {
            let factor = pow10_i128((-shift) as u8)
                .ok_or_else(|| data_exception("numeric overflow in division scaling"))?;
            let d = rhs
                .mantissa
                .checked_mul(factor)
                .ok_or_else(|| data_exception("numeric overflow in division"))?;
            (self.mantissa, d)
        };

        let neg = (num < 0) ^ (den < 0);
        let abs_num = num.unsigned_abs();
        let abs_den = den.unsigned_abs();
        let mut q = abs_num / abs_den;
        let r = abs_num % abs_den;
        if r.saturating_mul(2) >= abs_den {
            q = q
                .checked_add(1)
                .ok_or_else(|| data_exception("numeric overflow in division rounding"))?;
        }
        let signed = if neg {
            -(q as i128)
        } else {
            i128::try_from(q).map_err(|_| data_exception("numeric overflow in division"))?
        };
        Ok(Self {
            mantissa: signed,
            scale: result_scale,
        })
    }

    /// Converts this decimal to `f64`.
    pub fn to_f64(self) -> f64 {
        let mut val = self.mantissa as f64;
        if self.scale > 0 {
            val /= 10_f64.powi(i32::from(self.scale));
        }
        val
    }

    /// Compares two [`Numeric`] values numerically regardless of scale.
    pub fn cmp_numeric(self, rhs: Self) -> Ordering {
        let a = self.normalize();
        let b = rhs.normalize();
        if a.mantissa == 0 && b.mantissa == 0 {
            return Ordering::Equal;
        }
        if a.mantissa.is_negative() != b.mantissa.is_negative() {
            return a.mantissa.cmp(&b.mantissa);
        }
        let div_a = pow10_i128(a.scale).unwrap_or(1);
        let div_b = pow10_i128(b.scale).unwrap_or(1);
        let int_a = a.mantissa / div_a;
        let int_b = b.mantissa / div_b;
        if int_a != int_b {
            return int_a.cmp(&int_b);
        }
        // Compare fractional parts using string digits to avoid overflow at high scale.
        let frac_a = (a.mantissa % div_a).unsigned_abs();
        let frac_b = (b.mantissa % div_b).unsigned_abs();
        let sa = format!("{:0>width$}", frac_a, width = usize::from(a.scale));
        let sb = format!("{:0>width$}", frac_b, width = usize::from(b.scale));
        let ord = sa.cmp(&sb);
        if a.mantissa.is_negative() {
            ord.reverse()
        } else {
            ord
        }
    }
}

impl PartialEq for Numeric {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_numeric(*other) == Ordering::Equal
    }
}

impl Eq for Numeric {}

impl PartialOrd for Numeric {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Numeric {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_numeric(*other)
    }
}

impl Hash for Numeric {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let norm = self.normalize();
        norm.mantissa.hash(state);
        norm.scale.hash(state);
    }
}

impl fmt::Display for Numeric {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.mantissa < 0 { "-" } else { "" };
        let abs = self.mantissa.unsigned_abs();
        if self.scale == 0 {
            return write!(f, "{sign}{abs}");
        }
        let scale = usize::from(self.scale);
        let digits = abs.to_string();
        if digits.len() <= scale {
            write!(f, "{sign}0.")?;
            for _ in 0..(scale - digits.len()) {
                f.write_str("0")?;
            }
            f.write_str(&digits)
        } else {
            let split = digits.len() - scale;
            write!(f, "{sign}{}.{}", &digits[..split], &digits[split..])
        }
    }
}

impl FromStr for Numeric {
    type Err = DbError;

    fn from_str(s: &str) -> Result<Self> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(invalid_input("empty numeric literal"));
        }
        let (mant_part, exp_val) = match trimmed.find(['e', 'E']) {
            Some(idx) => {
                let exp: i32 = trimmed[idx + 1..]
                    .parse()
                    .map_err(|_| invalid_input(format!("invalid numeric exponent: '{trimmed}'")))?;
                (&trimmed[..idx], exp)
            }
            None => (trimmed, 0),
        };

        let (neg, unsigned) = if let Some(rest) = mant_part.strip_prefix('-') {
            (true, rest)
        } else if let Some(rest) = mant_part.strip_prefix('+') {
            (false, rest)
        } else {
            (false, mant_part)
        };

        if unsigned.is_empty() {
            return Err(invalid_input(format!(
                "invalid numeric literal: '{trimmed}'"
            )));
        }

        let (int_part, frac_part) = match unsigned.split_once('.') {
            Some((a, b)) => {
                if b.contains('.') {
                    return Err(invalid_input(format!(
                        "multiple decimal points in numeric literal: '{trimmed}'"
                    )));
                }
                (a, b)
            }
            None => (unsigned, ""),
        };

        if (int_part.is_empty() && frac_part.is_empty())
            || !int_part.bytes().all(|b| b.is_ascii_digit())
            || !frac_part.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(invalid_input(format!(
                "invalid numeric literal: '{trimmed}'"
            )));
        }

        let mut combined = String::with_capacity(int_part.len() + frac_part.len());
        combined.push_str(int_part);
        combined.push_str(frac_part);

        let mut raw_scale = i32::try_from(frac_part.len()).unwrap_or(i32::MAX) - exp_val;
        if raw_scale < 0 {
            let zeros = usize::try_from(-raw_scale).unwrap_or(usize::MAX);
            if zeros > 40 {
                return Err(data_exception(format!(
                    "numeric literal out of range: '{trimmed}'"
                )));
            }
            for _ in 0..zeros {
                combined.push('0');
            }
            raw_scale = 0;
        }
        if raw_scale > i32::from(MAX_NUMERIC_SCALE) {
            return Err(data_exception(format!(
                "numeric scale {raw_scale} exceeds maximum {MAX_NUMERIC_SCALE}"
            )));
        }

        let abs_mant: i128 = combined
            .parse()
            .map_err(|_| data_exception(format!("numeric literal out of range: '{trimmed}'")))?;
        let mantissa = if neg { -abs_mant } else { abs_mant };
        Self::new(mantissa, raw_scale as u8)
    }
}

// ============================================================================
// TemporalValue (UTC microseconds, ISO-8601 format & parse)
// ============================================================================

/// SQL temporal values backed by UTC microseconds (or days since Unix epoch for [`Self::Date`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TemporalValue {
    /// Calendar date as days since `1970-01-01`.
    Date(i32),
    /// Time of day as microseconds since midnight `[0, 86_400_000_000)`.
    Time(i64),
    /// Naive timestamp as microseconds since `1970-01-01T00:00:00`.
    Timestamp(i64),
    /// Timezone-aware timestamp as microseconds since `1970-01-01T00:00:00Z` (UTC).
    TimestampTz(i64),
    /// Signed duration as microseconds.
    Interval(i64),
}

impl TemporalValue {
    /// Converts a Gregorian `(year, month, day)` date to days since `1970-01-01`.
    /// Uses Howard Hinnant's proleptic Gregorian algorithm.
    fn days_from_civil(year: i32, month: u32, day: u32) -> Result<i32> {
        if !(1..=12).contains(&month) {
            return Err(invalid_input(format!("invalid month {month}")));
        }
        let max_day = days_in_month(year, month);
        if day < 1 || day > max_day {
            return Err(invalid_input(format!(
                "invalid day {day} for {year:04}-{month:02}"
            )));
        }
        let y = i64::from(year) - i64::from(month <= 2);
        let era = y.div_euclid(400);
        let yoe = y.rem_euclid(400);
        let m = i64::from(month);
        let d = i64::from(day);
        let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        let days = era * 146_097 + doe - 719_468;
        i32::try_from(days).map_err(|_| data_exception("date out of range"))
    }

    /// Converts days since `1970-01-01` to Gregorian `(year, month, day)`.
    fn civil_from_days(z: i32) -> (i32, u32, u32) {
        let z = i64::from(z) + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = mp + if mp < 10 { 3 } else { -9 };
        let year = y + i64::from(m <= 2);
        (year as i32, m as u32, d as u32)
    }

    /// Constructs a [`Self::Date`] from `(year, month, day)`.
    pub fn from_ymd(year: i32, month: u32, day: u32) -> Result<Self> {
        Ok(Self::Date(Self::days_from_civil(year, month, day)?))
    }

    /// Constructs a [`Self::Time`] from `(hour, minute, second, micros)`.
    pub fn from_hms_micros(hour: u32, minute: u32, second: u32, micros: u32) -> Result<Self> {
        if hour > 23 || minute > 59 || second > 59 || micros >= 1_000_000 {
            return Err(invalid_input(format!(
                "invalid time {hour:02}:{minute:02}:{second:02}.{micros:06}"
            )));
        }
        let total = i64::from(hour) * MICROS_PER_HOUR
            + i64::from(minute) * MICROS_PER_MIN
            + i64::from(second) * MICROS_PER_SEC
            + i64::from(micros);
        Ok(Self::Time(total))
    }

    /// Parses an ISO-8601 `YYYY-MM-DD` date string.
    pub fn parse_date(input: &str) -> Result<Self> {
        let s = input.trim();
        let parts: Vec<&str> = s.split('-').collect();
        if parts.len() != 3 || parts[0].len() != 4 || parts[1].len() != 2 || parts[2].len() != 2 {
            return Err(invalid_input(format!("invalid ISO-8601 date: '{s}'")));
        }
        let year: i32 = parts[0]
            .parse()
            .map_err(|_| invalid_input(format!("invalid year in date: '{s}'")))?;
        let month: u32 = parts[1]
            .parse()
            .map_err(|_| invalid_input(format!("invalid month in date: '{s}'")))?;
        let day: u32 = parts[2]
            .parse()
            .map_err(|_| invalid_input(format!("invalid day in date: '{s}'")))?;
        Self::from_ymd(year, month, day)
    }

    /// Parses an ISO-8601 `HH:MM:SS[.f...]` time string.
    pub fn parse_time(input: &str) -> Result<Self> {
        let micros = parse_time_micros(input.trim())?;
        Ok(Self::Time(micros))
    }

    /// Parses an ISO-8601 naive timestamp (`YYYY-MM-DD[T ]HH:MM:SS[.f...]`).
    pub fn parse_timestamp(input: &str) -> Result<Self> {
        let s = input.trim();
        let (date_part, time_part) = split_date_time(s)
            .ok_or_else(|| invalid_input(format!("invalid ISO-8601 timestamp: '{s}'")))?;
        let Self::Date(days) = Self::parse_date(date_part)? else {
            unreachable!()
        };
        let time_micros = parse_time_micros(time_part)?;
        let ts = i64::from(days)
            .checked_mul(MICROS_PER_DAY)
            .and_then(|d| d.checked_add(time_micros))
            .ok_or_else(|| data_exception("timestamp out of range"))?;
        Ok(Self::Timestamp(ts))
    }

    /// Parses an ISO-8601 UTC/offset timestamp (`YYYY-MM-DD[T ]HH:MM:SS[.f...](Z|+HH:MM|-HH:MM)`).
    pub fn parse_timestamptz(input: &str) -> Result<Self> {
        let s = input.trim();
        let (date_part, time_and_tz) = split_date_time(s)
            .ok_or_else(|| invalid_input(format!("invalid ISO-8601 timestamptz: '{s}'")))?;
        let Self::Date(days) = Self::parse_date(date_part)? else {
            unreachable!()
        };
        let (time_part, offset_micros) = split_tz_offset(time_and_tz)?;
        let time_micros = parse_time_micros(time_part)?;
        let local = i64::from(days)
            .checked_mul(MICROS_PER_DAY)
            .and_then(|d| d.checked_add(time_micros))
            .ok_or_else(|| data_exception("timestamptz out of range"))?;
        let utc = local
            .checked_sub(offset_micros)
            .ok_or_else(|| data_exception("timestamptz out of range"))?;
        Ok(Self::TimestampTz(utc))
    }

    /// Parses an ISO-8601 duration (`[-]P[nD][T[nH][nM][n[.f]S]]`).
    pub fn parse_interval(input: &str) -> Result<Self> {
        let s = input.trim();
        let (neg, body) = if let Some(rest) = s.strip_prefix('-') {
            (true, rest)
        } else if let Some(rest) = s.strip_prefix('+') {
            (false, rest)
        } else {
            (false, s)
        };
        let body = body
            .strip_prefix('P')
            .ok_or_else(|| invalid_input(format!("invalid ISO-8601 interval: '{s}'")))?;
        if body.is_empty() {
            return Err(invalid_input(format!("invalid ISO-8601 interval: '{s}'")));
        }

        let (date_part, time_part) = match body.split_once('T') {
            Some((d, t)) => (d, Some(t)),
            None => (body, None),
        };

        let mut total: i64 = 0;
        if !date_part.is_empty() {
            let mut num_buf = String::new();
            for ch in date_part.chars() {
                if ch.is_ascii_digit() {
                    num_buf.push(ch);
                } else if ch == 'D' {
                    let days: i64 = num_buf
                        .parse()
                        .map_err(|_| invalid_input(format!("invalid interval days: '{s}'")))?;
                    total = total
                        .checked_add(
                            days.checked_mul(MICROS_PER_DAY)
                                .ok_or_else(|| data_exception("interval overflow"))?,
                        )
                        .ok_or_else(|| data_exception("interval overflow"))?;
                    num_buf.clear();
                } else {
                    return Err(invalid_input(format!(
                        "unsupported interval designator '{ch}' in '{s}'"
                    )));
                }
            }
            if !num_buf.is_empty() {
                return Err(invalid_input(format!("trailing digits in interval: '{s}'")));
            }
        }

        if let Some(tp) = time_part {
            if tp.is_empty() {
                return Err(invalid_input(format!("empty time component in '{s}'")));
            }
            let mut num_buf = String::new();
            for ch in tp.chars() {
                if ch.is_ascii_digit() || ch == '.' {
                    num_buf.push(ch);
                } else if ch == 'H' {
                    let h: i64 = num_buf
                        .parse()
                        .map_err(|_| invalid_input(format!("invalid interval hours: '{s}'")))?;
                    total = total
                        .checked_add(
                            h.checked_mul(MICROS_PER_HOUR)
                                .ok_or_else(|| data_exception("interval overflow"))?,
                        )
                        .ok_or_else(|| data_exception("interval overflow"))?;
                    num_buf.clear();
                } else if ch == 'M' {
                    let m: i64 = num_buf
                        .parse()
                        .map_err(|_| invalid_input(format!("invalid interval minutes: '{s}'")))?;
                    total = total
                        .checked_add(
                            m.checked_mul(MICROS_PER_MIN)
                                .ok_or_else(|| data_exception("interval overflow"))?,
                        )
                        .ok_or_else(|| data_exception("interval overflow"))?;
                    num_buf.clear();
                } else if ch == 'S' {
                    let us = parse_seconds_to_micros(&num_buf)
                        .map_err(|_| invalid_input(format!("invalid interval seconds: '{s}'")))?;
                    total = total
                        .checked_add(us)
                        .ok_or_else(|| data_exception("interval overflow"))?;
                    num_buf.clear();
                } else {
                    return Err(invalid_input(format!(
                        "unsupported interval designator '{ch}' in '{s}'"
                    )));
                }
            }
            if !num_buf.is_empty() {
                return Err(invalid_input(format!("trailing digits in interval: '{s}'")));
            }
        }

        Ok(Self::Interval(if neg { -total } else { total }))
    }

    /// Parses any supported ISO-8601 temporal string by detecting its form.
    pub fn from_iso8601(input: &str) -> Result<Self> {
        let s = input.trim();
        if s.starts_with('P') || s.starts_with("-P") || s.starts_with("+P") {
            return Self::parse_interval(s);
        }
        if s.contains('T') || s.contains(' ') {
            if let Some((_, t)) = split_date_time(s)
                && (t.ends_with('Z')
                    || t.ends_with('z')
                    || t.contains('+')
                    || t.rfind('-').is_some())
            {
                return Self::parse_timestamptz(s);
            }
            return Self::parse_timestamp(s);
        }
        if s.contains(':') {
            return Self::parse_time(s);
        }
        Self::parse_date(s)
    }

    /// Formats this temporal value in canonical ISO-8601 format.
    pub fn to_iso8601(self) -> String {
        match self {
            Self::Date(days) => {
                let (y, m, d) = Self::civil_from_days(days);
                format!("{y:04}-{m:02}-{d:02}")
            }
            Self::Time(micros) => format_time_micros(micros),
            Self::Timestamp(us) => {
                let days = us.div_euclid(MICROS_PER_DAY) as i32;
                let tod = us.rem_euclid(MICROS_PER_DAY);
                let (y, m, d) = Self::civil_from_days(days);
                format!("{y:04}-{m:02}-{d:02}T{}", format_time_micros(tod))
            }
            Self::TimestampTz(us) => {
                let days = us.div_euclid(MICROS_PER_DAY) as i32;
                let tod = us.rem_euclid(MICROS_PER_DAY);
                let (y, m, d) = Self::civil_from_days(days);
                format!("{y:04}-{m:02}-{d:02}T{}Z", format_time_micros(tod))
            }
            Self::Interval(us) => {
                let neg = us < 0;
                let mut rem = us.unsigned_abs();
                let days = rem / MICROS_PER_DAY as u64;
                rem %= MICROS_PER_DAY as u64;
                let hours = rem / MICROS_PER_HOUR as u64;
                rem %= MICROS_PER_HOUR as u64;
                let mins = rem / MICROS_PER_MIN as u64;
                rem %= MICROS_PER_MIN as u64;
                let secs = rem / MICROS_PER_SEC as u64;
                let frac = rem % MICROS_PER_SEC as u64;

                let mut out = String::new();
                if neg {
                    out.push('-');
                }
                out.push('P');
                if days > 0 {
                    out.push_str(&format!("{days}D"));
                }
                if hours > 0 || mins > 0 || secs > 0 || frac > 0 || days == 0 {
                    out.push('T');
                    if hours > 0 {
                        out.push_str(&format!("{hours}H"));
                    }
                    if mins > 0 {
                        out.push_str(&format!("{mins}M"));
                    }
                    if frac > 0 {
                        let mut fs = format!("{frac:06}");
                        while fs.ends_with('0') {
                            fs.pop();
                        }
                        out.push_str(&format!("{secs}.{fs}S"));
                    } else if secs > 0 || (hours == 0 && mins == 0 && days == 0) {
                        out.push_str(&format!("{secs}S"));
                    }
                }
                out
            }
        }
    }

    /// Returns the calendar `(year, month, day)` components for date/timestamp variants.
    pub fn to_ymd(self) -> Option<(i32, u32, u32)> {
        match self {
            Self::Date(days) => Some(Self::civil_from_days(days)),
            Self::Timestamp(us) | Self::TimestampTz(us) => {
                let days = us.div_euclid(MICROS_PER_DAY) as i32;
                Some(Self::civil_from_days(days))
            }
            Self::Time(_) | Self::Interval(_) => None,
        }
    }
}

impl fmt::Display for TemporalValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_iso8601())
    }
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn split_date_time(s: &str) -> Option<(&str, &str)> {
    s.split_once('T').or_else(|| s.split_once(' '))
}

fn split_tz_offset(s: &str) -> Result<(&str, i64)> {
    if let Some(rest) = s.strip_suffix('Z').or_else(|| s.strip_suffix('z')) {
        return Ok((rest, 0));
    }
    if let Some(idx) = s.rfind(['+', '-']) {
        let time_part = &s[..idx];
        let sign: i64 = if &s[idx..=idx] == "-" { -1 } else { 1 };
        let off = &s[idx + 1..];
        let (hh, mm) = off
            .split_once(':')
            .ok_or_else(|| invalid_input(format!("invalid timezone offset: '{off}'")))?;
        let h: i64 = hh
            .parse()
            .map_err(|_| invalid_input(format!("invalid timezone hour: '{off}'")))?;
        let m: i64 = mm
            .parse()
            .map_err(|_| invalid_input(format!("invalid timezone minute: '{off}'")))?;
        if !(0..=23).contains(&h) || !(0..=59).contains(&m) {
            return Err(invalid_input(format!(
                "timezone offset out of range: '{off}'"
            )));
        }
        return Ok((time_part, sign * (h * MICROS_PER_HOUR + m * MICROS_PER_MIN)));
    }
    Err(invalid_input(format!("missing timezone offset in '{s}'")))
}

fn parse_time_micros(s: &str) -> Result<i64> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 3 || parts[0].len() != 2 || parts[1].len() != 2 {
        return Err(invalid_input(format!("invalid ISO-8601 time: '{s}'")));
    }
    let hour: u32 = parts[0]
        .parse()
        .map_err(|_| invalid_input(format!("invalid hour in time: '{s}'")))?;
    let minute: u32 = parts[1]
        .parse()
        .map_err(|_| invalid_input(format!("invalid minute in time: '{s}'")))?;
    let sec_micros = parse_seconds_to_micros(parts[2])
        .map_err(|_| invalid_input(format!("invalid seconds in time: '{s}'")))?;
    if hour > 23 || minute > 59 || sec_micros >= MICROS_PER_MIN {
        return Err(invalid_input(format!("time out of range: '{s}'")));
    }
    Ok(i64::from(hour) * MICROS_PER_HOUR + i64::from(minute) * MICROS_PER_MIN + sec_micros)
}

fn parse_seconds_to_micros(s: &str) -> Result<i64> {
    let (sec_str, frac_str) = match s.split_once('.') {
        Some((a, b)) => (a, b),
        None => (s, ""),
    };
    let secs: i64 = sec_str
        .parse()
        .map_err(|_| invalid_input(format!("invalid seconds: '{s}'")))?;
    if !frac_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid_input(format!("invalid fractional seconds: '{s}'")));
    }
    let mut micros: i64 = 0;
    let mut weight = 100_000_i64;
    for b in frac_str.bytes().take(6) {
        micros += i64::from(b - b'0') * weight;
        weight /= 10;
    }
    secs.checked_mul(MICROS_PER_SEC)
        .and_then(|v| v.checked_add(micros))
        .ok_or_else(|| data_exception("seconds overflow"))
}

fn format_time_micros(micros: i64) -> String {
    let mut rem = micros.rem_euclid(MICROS_PER_DAY);
    let h = rem / MICROS_PER_HOUR;
    rem %= MICROS_PER_HOUR;
    let m = rem / MICROS_PER_MIN;
    rem %= MICROS_PER_MIN;
    let s = rem / MICROS_PER_SEC;
    let frac = rem % MICROS_PER_SEC;
    if frac == 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        let mut fs = format!("{frac:06}");
        while fs.ends_with('0') {
            fs.pop();
        }
        format!("{h:02}:{m:02}:{s:02}.{fs}")
    }
}

// ============================================================================
// UuidValue (16-byte compact UUID + deterministic v7 generator)
// ============================================================================

/// Compact 16-byte UUID value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UuidValue([u8; 16]);

impl UuidValue {
    /// The nil UUID (`00000000-0000-0000-0000-000000000000`).
    pub const NIL: Self = Self([0_u8; 16]);

    /// Constructs a UUID from 16 raw bytes.
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// Borrows the raw 16-byte representation.
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// Consumes the UUID and returns the raw 16-byte array.
    pub const fn into_bytes(self) -> [u8; 16] {
        self.0
    }

    /// Returns the UUID version nibble (`0..=15`).
    pub const fn version(&self) -> u8 {
        self.0[6] >> 4
    }

    /// Returns the UUID variant bits from octet 8 (`self.0[8] >> 6`).
    pub const fn variant(&self) -> u8 {
        self.0[8] >> 6
    }

    /// Extracts the 48-bit big-endian Unix millisecond timestamp for v7 UUIDs.
    pub fn timestamp_ms(&self) -> Option<u64> {
        if self.version() != 7 {
            return None;
        }
        let mut buf = [0_u8; 8];
        buf[2..8].copy_from_slice(&self.0[0..6]);
        Some(u64::from_be_bytes(buf))
    }

    /// Deterministically builds an RFC 9562 UUIDv7 from a Unix millisecond timestamp
    /// and 10 caller-supplied bytes (entropy / monotonic sequence).
    pub fn new_v7_deterministic(timestamp_ms: u64, rand_bytes: [u8; 10]) -> Self {
        let mut bytes = [0_u8; 16];
        let ts_bytes = timestamp_ms.to_be_bytes();
        bytes[0..6].copy_from_slice(&ts_bytes[2..8]);
        bytes[6..16].copy_from_slice(&rand_bytes);
        // Set version 7 (0b0111) in the high nibble of byte 6.
        bytes[6] = (bytes[6] & 0x0F) | 0x70;
        // Set RFC 9562 variant (0b10) in the two most significant bits of byte 8.
        bytes[8] = (bytes[8] & 0x3F) | 0x80;
        Self(bytes)
    }

    /// Convenience deterministic UUIDv7 generator using a timestamp, seed, and sequence number.
    pub fn new_v7_from_seed(timestamp_ms: u64, seed: u64, seq: u16) -> Self {
        let mixed = splitmix64(seed ^ u64::from(seq));
        let mut rand_bytes = [0_u8; 10];
        let seq_be = seq.to_be_bytes();
        rand_bytes[0] = seq_be[0];
        rand_bytes[1] = seq_be[1];
        rand_bytes[2..10].copy_from_slice(&mixed.to_be_bytes());
        Self::new_v7_deterministic(timestamp_ms, rand_bytes)
    }

    /// Parses a hyphenated (`8-4-4-4-12`) or compact 32-hex UUID string.
    pub fn parse(input: &str) -> Result<Self> {
        input.parse()
    }
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

impl fmt::Display for UuidValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = &self.0;
        write!(
            f,
            "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            b[0],
            b[1],
            b[2],
            b[3],
            b[4],
            b[5],
            b[6],
            b[7],
            b[8],
            b[9],
            b[10],
            b[11],
            b[12],
            b[13],
            b[14],
            b[15]
        )
    }
}

impl FromStr for UuidValue {
    type Err = DbError;

    fn from_str(s: &str) -> Result<Self> {
        let trimmed = s.trim();
        let hex: String = if trimmed.len() == 36 {
            let bytes = trimmed.as_bytes();
            if bytes[8] != b'-' || bytes[13] != b'-' || bytes[18] != b'-' || bytes[23] != b'-' {
                return Err(invalid_input(format!("invalid UUID format: '{trimmed}'")));
            }
            trimmed.chars().filter(|&c| c != '-').collect()
        } else if trimmed.len() == 32 {
            trimmed.to_string()
        } else {
            return Err(invalid_input(format!("invalid UUID length: '{trimmed}'")));
        };

        let mut out = [0_u8; 16];
        let hbytes = hex.as_bytes();
        for (i, slot) in out.iter_mut().enumerate() {
            let hi = hex_digit(hbytes[i * 2])
                .ok_or_else(|| invalid_input(format!("invalid hex in UUID: '{trimmed}'")))?;
            let lo = hex_digit(hbytes[i * 2 + 1])
                .ok_or_else(|| invalid_input(format!("invalid hex in UUID: '{trimmed}'")))?;
            *slot = (hi << 4) | lo;
        }
        Ok(Self(out))
    }
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// ============================================================================
// JsonbValue (sorted-key binary representation + ->, ->>, @>, ?)
// ============================================================================

/// Canonical JSONB value with sorted object keys and a compact binary encoding.
#[derive(Clone, Debug)]
pub enum JsonbValue {
    /// JSON `null`.
    Null,
    /// JSON boolean.
    Bool(bool),
    /// Exact JSON integer.
    Int(i64),
    /// Floating-point JSON number.
    Float(f64),
    /// UTF-8 JSON string.
    String(String),
    /// Ordered JSON array.
    Array(Vec<JsonbValue>),
    /// Sorted-key JSON object.
    Object(BTreeMap<String, JsonbValue>),
}

const JSONB_TAG_NULL: u8 = 0;
const JSONB_TAG_FALSE: u8 = 1;
const JSONB_TAG_TRUE: u8 = 2;
const JSONB_TAG_INT: u8 = 3;
const JSONB_TAG_FLOAT: u8 = 4;
const JSONB_TAG_STRING: u8 = 5;
const JSONB_TAG_ARRAY: u8 = 6;
const JSONB_TAG_OBJECT: u8 = 7;

impl JsonbValue {
    /// Parses an RFC 8259 JSON string into a canonical [`JsonbValue`].
    pub fn parse(input: &str) -> Result<Self> {
        input.parse()
    }

    /// Encodes this value into a deterministic sorted-key binary representation.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_into(&mut out);
        out
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        match self {
            Self::Null => out.push(JSONB_TAG_NULL),
            Self::Bool(false) => out.push(JSONB_TAG_FALSE),
            Self::Bool(true) => out.push(JSONB_TAG_TRUE),
            Self::Int(v) => {
                out.push(JSONB_TAG_INT);
                out.extend_from_slice(&v.to_le_bytes());
            }
            Self::Float(v) => {
                out.push(JSONB_TAG_FLOAT);
                out.extend_from_slice(&v.to_le_bytes());
            }
            Self::String(s) => {
                out.push(JSONB_TAG_STRING);
                out.extend_from_slice(&(s.len() as u32).to_le_bytes());
                out.extend_from_slice(s.as_bytes());
            }
            Self::Array(items) => {
                out.push(JSONB_TAG_ARRAY);
                out.extend_from_slice(&(items.len() as u32).to_le_bytes());
                for item in items {
                    item.encode_into(out);
                }
            }
            Self::Object(map) => {
                out.push(JSONB_TAG_OBJECT);
                out.extend_from_slice(&(map.len() as u32).to_le_bytes());
                // BTreeMap yields keys in sorted lexicographical order.
                for (k, v) in map {
                    out.extend_from_slice(&(k.len() as u32).to_le_bytes());
                    out.extend_from_slice(k.as_bytes());
                    v.encode_into(out);
                }
            }
        }
    }

    /// Decodes a [`JsonbValue`] produced by [`Self::to_bytes`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut pos = 0;
        let val = Self::decode_from(bytes, &mut pos)?;
        if pos != bytes.len() {
            return Err(invalid_input("trailing bytes in JSONB payload"));
        }
        Ok(val)
    }

    fn decode_from(bytes: &[u8], pos: &mut usize) -> Result<Self> {
        let tag = *bytes
            .get(*pos)
            .ok_or_else(|| invalid_input("unexpected EOF in JSONB payload"))?;
        *pos += 1;
        match tag {
            JSONB_TAG_NULL => Ok(Self::Null),
            JSONB_TAG_FALSE => Ok(Self::Bool(false)),
            JSONB_TAG_TRUE => Ok(Self::Bool(true)),
            JSONB_TAG_INT => {
                let raw = read_slice(bytes, pos, 8)?;
                Ok(Self::Int(i64::from_le_bytes(raw.try_into().unwrap())))
            }
            JSONB_TAG_FLOAT => {
                let raw = read_slice(bytes, pos, 8)?;
                Ok(Self::Float(f64::from_le_bytes(raw.try_into().unwrap())))
            }
            JSONB_TAG_STRING => {
                let s = read_len_string(bytes, pos)?;
                Ok(Self::String(s))
            }
            JSONB_TAG_ARRAY => {
                let len = read_u32(bytes, pos)? as usize;
                let mut items = Vec::with_capacity(len);
                for _ in 0..len {
                    items.push(Self::decode_from(bytes, pos)?);
                }
                Ok(Self::Array(items))
            }
            JSONB_TAG_OBJECT => {
                let len = read_u32(bytes, pos)? as usize;
                let mut map = BTreeMap::new();
                for _ in 0..len {
                    let k = read_len_string(bytes, pos)?;
                    let v = Self::decode_from(bytes, pos)?;
                    map.insert(k, v);
                }
                Ok(Self::Object(map))
            }
            other => Err(invalid_input(format!("unknown JSONB tag byte: {other}"))),
        }
    }

    /// Object key lookup equivalent to SQL `-> 'key'`.
    pub fn get_key(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Object(map) => map.get(key),
            _ => None,
        }
    }

    /// Array index lookup equivalent to SQL `-> index`.
    pub fn get_index(&self, index: usize) -> Option<&Self> {
        match self {
            Self::Array(items) => items.get(index),
            _ => None,
        }
    }

    /// Traverses a path of object keys or numeric array indices (`#>`).
    pub fn get_path(&self, path: &[&str]) -> Option<&Self> {
        let mut cur = self;
        for segment in path {
            cur = match cur {
                Self::Object(map) => map.get(*segment)?,
                Self::Array(items) => {
                    let idx: usize = segment.parse().ok()?;
                    items.get(idx)?
                }
                _ => return None,
            };
        }
        Some(cur)
    }

    /// Extracts an object field as text equivalent to SQL `->> 'key'`.
    pub fn get_key_text(&self, key: &str) -> Option<String> {
        self.get_key(key).and_then(Self::as_text)
    }

    /// Extracts an array element as text equivalent to SQL `->> index`.
    pub fn get_index_text(&self, index: usize) -> Option<String> {
        self.get_index(index).and_then(Self::as_text)
    }

    /// Traverses a path and returns the target value as text (`#>>`).
    pub fn get_path_text(&self, path: &[&str]) -> Option<String> {
        self.get_path(path).and_then(Self::as_text)
    }

    /// Returns the PostgreSQL `->>` text representation of this value (`None` for `Null`).
    pub fn as_text(&self) -> Option<String> {
        match self {
            Self::Null => None,
            Self::String(s) => Some(s.clone()),
            other => Some(other.to_json_string()),
        }
    }

    /// PostgreSQL containment operator `@>`: returns `true` if `self` contains `other`.
    pub fn contains(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Object(a), Self::Object(b)) => b
                .iter()
                .all(|(k, v)| a.get(k).is_some_and(|av| av.contains(v))),
            (Self::Array(a), Self::Array(b)) => {
                b.iter().all(|bv| a.iter().any(|av| av.contains(bv)))
            }
            (Self::Array(a), scalar) => a.iter().any(|av| av.contains(scalar)),
            _ => self == other,
        }
    }

    /// PostgreSQL key-exists operator `?`.
    pub fn has_key(&self, key: &str) -> bool {
        match self {
            Self::Object(map) => map.contains_key(key),
            Self::Array(items) => items
                .iter()
                .any(|item| matches!(item, Self::String(s) if s == key)),
            Self::String(s) => s == key,
            _ => false,
        }
    }

    /// PostgreSQL `?|` operator: returns `true` if any of `keys` exist.
    pub fn has_any_key(&self, keys: &[&str]) -> bool {
        keys.iter().any(|k| self.has_key(k))
    }

    /// PostgreSQL `?&` operator: returns `true` if all of `keys` exist.
    pub fn has_all_keys(&self, keys: &[&str]) -> bool {
        keys.iter().all(|k| self.has_key(k))
    }

    /// Serializes this value into canonical sorted-key JSON text.
    pub fn to_json_string(&self) -> String {
        let mut out = String::new();
        self.fmt_json(&mut out);
        out
    }

    fn fmt_json(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Self::Int(v) => out.push_str(&v.to_string()),
            Self::Float(v) => {
                if v.is_finite() {
                    out.push_str(&v.to_string());
                } else {
                    out.push_str("null");
                }
            }
            Self::String(s) => write_json_string(s, out),
            Self::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.fmt_json(out);
                }
                out.push(']');
            }
            Self::Object(map) => {
                out.push('{');
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_json_string(k, out);
                    out.push(':');
                    v.fmt_json(out);
                }
                out.push('}');
            }
        }
    }
}

impl PartialEq for JsonbValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Int(a), Self::Int(b)) => a == b,
            (Self::Float(a), Self::Float(b)) => a.to_bits() == b.to_bits() || a == b,
            (Self::Int(a), Self::Float(b)) => (*a as f64) == *b,
            (Self::Float(a), Self::Int(b)) => *a == (*b as f64),
            (Self::String(a), Self::String(b)) => a == b,
            (Self::Array(a), Self::Array(b)) => a == b,
            (Self::Object(a), Self::Object(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for JsonbValue {}

impl fmt::Display for JsonbValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_json_string())
    }
}

impl FromStr for JsonbValue {
    type Err = DbError;

    fn from_str(s: &str) -> Result<Self> {
        let mut parser = JsonParser {
            bytes: s.as_bytes(),
            pos: 0,
        };
        parser.skip_ws();
        let val = parser.parse_value()?;
        parser.skip_ws();
        if parser.pos != parser.bytes.len() {
            return Err(invalid_input("trailing characters after JSON value"));
        }
        Ok(val)
    }
}

fn read_slice<'a>(bytes: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = pos
        .checked_add(len)
        .ok_or_else(|| invalid_input("JSONB length overflow"))?;
    let slice = bytes
        .get(*pos..end)
        .ok_or_else(|| invalid_input("unexpected EOF in JSONB payload"))?;
    *pos = end;
    Ok(slice)
}

fn read_u32(bytes: &[u8], pos: &mut usize) -> Result<u32> {
    let raw = read_slice(bytes, pos, 4)?;
    Ok(u32::from_le_bytes(raw.try_into().unwrap()))
}

fn read_len_string(bytes: &[u8], pos: &mut usize) -> Result<String> {
    let len = read_u32(bytes, pos)? as usize;
    let raw = read_slice(bytes, pos, len)?;
    String::from_utf8(raw.to_vec()).map_err(|_| invalid_input("invalid UTF-8 in JSONB string"))
}

fn write_json_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<JsonbValue> {
        self.skip_ws();
        match self.peek() {
            Some(b'n') => {
                self.expect_literal(b"null")?;
                Ok(JsonbValue::Null)
            }
            Some(b't') => {
                self.expect_literal(b"true")?;
                Ok(JsonbValue::Bool(true))
            }
            Some(b'f') => {
                self.expect_literal(b"false")?;
                Ok(JsonbValue::Bool(false))
            }
            Some(b'"') => Ok(JsonbValue::String(self.parse_string()?)),
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_object(),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(b) => Err(invalid_input(format!(
                "unexpected byte '{}' in JSON",
                b as char
            ))),
            None => Err(invalid_input("unexpected EOF in JSON")),
        }
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<()> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(invalid_input("invalid JSON literal"))
        }
    }

    fn parse_string(&mut self) -> Result<String> {
        if self.peek() != Some(b'"') {
            return Err(invalid_input("expected '\"' in JSON string"));
        }
        self.pos += 1;
        let mut out = String::new();
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            if b == b'"' {
                return Ok(out);
            }
            if b == b'\\' {
                let esc = *self
                    .bytes
                    .get(self.pos)
                    .ok_or_else(|| invalid_input("unterminated escape in JSON string"))?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let slice = self
                            .bytes
                            .get(self.pos..self.pos + 4)
                            .ok_or_else(|| invalid_input("short \\u escape in JSON string"))?;
                        self.pos += 4;
                        let hex = std::str::from_utf8(slice)
                            .map_err(|_| invalid_input("invalid \\u escape"))?;
                        let code = u32::from_str_radix(hex, 16)
                            .map_err(|_| invalid_input("invalid hex in \\u escape"))?;
                        let ch = char::from_u32(code)
                            .ok_or_else(|| invalid_input("invalid scalar value in \\u escape"))?;
                        out.push(ch);
                    }
                    _ => return Err(invalid_input("invalid escape character in JSON string")),
                }
            } else {
                // Multi-byte UTF-8 pass-through.
                if b < 0x80 {
                    out.push(b as char);
                } else {
                    let start = self.pos - 1;
                    let width = if b & 0xE0 == 0xC0 {
                        2
                    } else if b & 0xF0 == 0xE0 {
                        3
                    } else if b & 0xF8 == 0xF0 {
                        4
                    } else {
                        return Err(invalid_input("invalid UTF-8 lead byte in JSON string"));
                    };
                    let end = start + width;
                    let slice = self
                        .bytes
                        .get(start..end)
                        .ok_or_else(|| invalid_input("truncated UTF-8 in JSON string"))?;
                    let ch_str = std::str::from_utf8(slice)
                        .map_err(|_| invalid_input("invalid UTF-8 sequence in JSON string"))?;
                    out.push_str(ch_str);
                    self.pos = end;
                }
            }
        }
        Err(invalid_input("unterminated JSON string"))
    }

    fn parse_number(&mut self) -> Result<JsonbValue> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| invalid_input("invalid JSON number"))?;
        if !is_float && let Ok(v) = text.parse::<i64>() {
            return Ok(JsonbValue::Int(v));
        }
        let f: f64 = text
            .parse()
            .map_err(|_| invalid_input(format!("invalid JSON number: '{text}'")))?;
        if !f.is_finite() {
            return Err(invalid_input(format!("non-finite JSON number: '{text}'")));
        }
        Ok(JsonbValue::Float(f))
    }

    fn parse_array(&mut self) -> Result<JsonbValue> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonbValue::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonbValue::Array(items));
                }
                _ => return Err(invalid_input("expected ',' or ']' in JSON array")),
            }
        }
    }

    fn parse_object(&mut self) -> Result<JsonbValue> {
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonbValue::Object(map));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(invalid_input("expected ':' after JSON object key"));
            }
            self.pos += 1;
            let value = self.parse_value()?;
            map.insert(key, value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonbValue::Object(map));
                }
                _ => return Err(invalid_input("expected ',' or '}' in JSON object")),
            }
        }
    }
}

// ============================================================================
// VectorValue (fixed-dim f32 embedding with distance metrics & dim validation)
// ============================================================================

/// Fixed-dimension `f32` embedding vector with distance metrics and validation.
#[derive(Clone, Debug, PartialEq)]
pub struct VectorValue {
    dim: usize,
    values: Vec<f32>,
}

impl VectorValue {
    /// Creates a new vector after verifying all components are finite.
    pub fn new(values: Vec<f32>) -> Result<Self> {
        if values.iter().any(|v| !v.is_finite()) {
            return Err(invalid_input("vector components must be finite"));
        }
        let dim = values.len();
        Ok(Self { dim, values })
    }

    /// Creates a new vector verifying exact dimension `expected_dim` and finiteness.
    pub fn with_dim(expected_dim: usize, values: Vec<f32>) -> Result<Self> {
        if values.len() != expected_dim {
            return Err(data_exception(format!(
                "vector dimension mismatch: expected {expected_dim}, got {}",
                values.len()
            )));
        }
        Self::new(values)
    }

    /// Returns the vector dimensionality.
    pub const fn dim(&self) -> usize {
        self.dim
    }

    /// Returns the underlying component slice.
    pub fn as_slice(&self) -> &[f32] {
        &self.values
    }

    /// Validates that this vector matches `expected_dim`.
    pub fn validate_dim(&self, expected_dim: usize) -> Result<()> {
        if self.dim != expected_dim {
            return Err(data_exception(format!(
                "vector dimension mismatch: expected {expected_dim}, got {}",
                self.dim
            )));
        }
        Ok(())
    }

    fn ensure_same_dim(&self, other: &Self) -> Result<()> {
        if self.dim != other.dim {
            return Err(data_exception(format!(
                "different vector dimensions {} and {}",
                self.dim, other.dim
            )));
        }
        Ok(())
    }

    /// Returns the Euclidean (L2) norm of the vector.
    pub fn norm(&self) -> f32 {
        self.values.iter().map(|x| x * x).sum::<f32>().sqrt()
    }

    /// Computes Euclidean (L2) distance (`<->`).
    pub fn l2_distance(&self, other: &Self) -> Result<f32> {
        self.ensure_same_dim(other)?;
        let sq: f32 = self
            .values
            .iter()
            .zip(&other.values)
            .map(|(a, b)| {
                let d = a - b;
                d * d
            })
            .sum();
        Ok(sq.sqrt())
    }

    /// Computes the dot / inner product.
    pub fn inner_product(&self, other: &Self) -> Result<f32> {
        self.ensure_same_dim(other)?;
        Ok(self
            .values
            .iter()
            .zip(&other.values)
            .map(|(a, b)| a * b)
            .sum())
    }

    /// Computes negative inner product (`<#>`, matching pgvector distance convention).
    pub fn negative_inner_product(&self, other: &Self) -> Result<f32> {
        Ok(-self.inner_product(other)?)
    }

    /// Computes cosine similarity in `[-1.0, 1.0]`.
    pub fn cosine_similarity(&self, other: &Self) -> Result<f32> {
        self.ensure_same_dim(other)?;
        let na = self.norm();
        let nb = other.norm();
        if na == 0.0 || nb == 0.0 {
            return Err(data_exception(
                "cosine similarity is undefined for zero-norm vectors",
            ));
        }
        let dot = self.inner_product(other)?;
        Ok((dot / (na * nb)).clamp(-1.0, 1.0))
    }

    /// Computes cosine distance (`1.0 - cosine_similarity`, pgvector `<=>`).
    pub fn cosine_distance(&self, other: &Self) -> Result<f32> {
        Ok(1.0 - self.cosine_similarity(other)?)
    }

    /// Parses a bracketed vector literal such as `"[1.0, 2.5, -3]"`.
    pub fn parse(input: &str) -> Result<Self> {
        input.parse()
    }
}

impl fmt::Display for VectorValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[")?;
        for (i, v) in self.values.iter().enumerate() {
            if i > 0 {
                f.write_str(",")?;
            }
            write!(f, "{v}")?;
        }
        f.write_str("]")
    }
}

impl FromStr for VectorValue {
    type Err = DbError;

    fn from_str(s: &str) -> Result<Self> {
        let trimmed = s.trim();
        let inner = trimmed
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .ok_or_else(|| invalid_input(format!("invalid vector literal: '{trimmed}'")))?;
        if inner.trim().is_empty() {
            return Self::new(Vec::new());
        }
        let mut values = Vec::new();
        for part in inner.split(',') {
            let v: f32 = part
                .trim()
                .parse()
                .map_err(|_| invalid_input(format!("invalid float in vector: '{part}'")))?;
            values.push(v);
        }
        Self::new(values)
    }
}

// ============================================================================
// ThreeValuedBool (SQL 3VL truth tables)
// ============================================================================

/// SQL three-valued logic boolean (`TRUE`, `FALSE`, `UNKNOWN`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ThreeValuedBool {
    /// Definitely true.
    True,
    /// Definitely false.
    False,
    /// Indeterminate (`NULL` predicate result).
    Unknown,
}

impl ThreeValuedBool {
    /// Converts `Option<bool>` (`None` -> [`Self::Unknown`]).
    pub const fn from_option(opt: Option<bool>) -> Self {
        match opt {
            Some(true) => Self::True,
            Some(false) => Self::False,
            None => Self::Unknown,
        }
    }

    /// Converts back to `Option<bool>` ([`Self::Unknown`] -> `None`).
    pub const fn to_option(self) -> Option<bool> {
        match self {
            Self::True => Some(true),
            Self::False => Some(false),
            Self::Unknown => None,
        }
    }

    /// SQL `AND` truth table.
    pub const fn sql_and(self, rhs: Self) -> Self {
        match (self, rhs) {
            (Self::False, _) | (_, Self::False) => Self::False,
            (Self::True, Self::True) => Self::True,
            _ => Self::Unknown,
        }
    }

    /// SQL `OR` truth table.
    pub const fn sql_or(self, rhs: Self) -> Self {
        match (self, rhs) {
            (Self::True, _) | (_, Self::True) => Self::True,
            (Self::False, Self::False) => Self::False,
            _ => Self::Unknown,
        }
    }

    /// SQL `NOT` truth table.
    pub const fn sql_not(self) -> Self {
        match self {
            Self::True => Self::False,
            Self::False => Self::True,
            Self::Unknown => Self::Unknown,
        }
    }

    /// SQL `IS TRUE`.
    pub const fn is_true(self) -> bool {
        matches!(self, Self::True)
    }

    /// SQL `IS FALSE`.
    pub const fn is_false(self) -> bool {
        matches!(self, Self::False)
    }

    /// SQL `IS UNKNOWN`.
    pub const fn is_unknown(self) -> bool {
        matches!(self, Self::Unknown)
    }

    /// SQL `IS NOT TRUE`.
    pub const fn is_not_true(self) -> bool {
        !self.is_true()
    }

    /// SQL `IS NOT FALSE`.
    pub const fn is_not_false(self) -> bool {
        !self.is_false()
    }

    /// SQL `IS NOT UNKNOWN`.
    pub const fn is_not_unknown(self) -> bool {
        !self.is_unknown()
    }
}

impl fmt::Display for ThreeValuedBool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::True => f.write_str("TRUE"),
            Self::False => f.write_str("FALSE"),
            Self::Unknown => f.write_str("UNKNOWN"),
        }
    }
}

// ============================================================================
// TypedValue & cast_value
// ============================================================================

/// Strongly typed runtime SQL value aligned with [`ColumnType`].
#[derive(Clone, Debug, PartialEq)]
pub enum TypedValue {
    /// SQL `NULL`.
    Null,
    /// `BOOLEAN`.
    Boolean(bool),
    /// `INTEGER` (32-bit signed).
    Int(i32),
    /// `BIGINT` (64-bit signed).
    BigInt(i64),
    /// `DOUBLE PRECISION` / `REAL`.
    Float(f64),
    /// Exact `NUMERIC` / `DECIMAL`.
    Numeric(Numeric),
    /// UTF-8 `TEXT` / `VARCHAR`.
    Text(String),
    /// Binary `BYTEA`.
    Bytes(Vec<u8>),
    /// Temporal value (`DATE`, `TIME`, `TIMESTAMP`, `TIMESTAMPTZ`, `INTERVAL`).
    Temporal(TemporalValue),
    /// 16-byte `UUID`.
    Uuid(UuidValue),
    /// Canonical `JSONB`.
    Jsonb(JsonbValue),
    /// Fixed-dim `VECTOR(n)`.
    Vector(VectorValue),
}

impl TypedValue {
    /// Returns the planner [`ColumnType`] corresponding to this runtime value.
    pub fn column_type(&self) -> ColumnType {
        match self {
            Self::Null => ColumnType::Null,
            Self::Boolean(_) => ColumnType::Boolean,
            Self::Int(_) => ColumnType::Int,
            Self::BigInt(_) => ColumnType::BigInt,
            Self::Float(_) => ColumnType::Float,
            Self::Numeric(_) => ColumnType::Numeric,
            Self::Text(_) => ColumnType::Text,
            Self::Bytes(_) => ColumnType::Bytes,
            Self::Temporal(TemporalValue::Date(_)) => ColumnType::Date,
            Self::Temporal(_) => ColumnType::Timestamp,
            Self::Uuid(_) => ColumnType::Uuid,
            Self::Jsonb(_) => ColumnType::Json,
            Self::Vector(v) => ColumnType::Vector(Some(v.dim())),
        }
    }
}

impl fmt::Display for TypedValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => f.write_str("NULL"),
            Self::Boolean(b) => f.write_str(if *b { "true" } else { "false" }),
            Self::Int(v) => write!(f, "{v}"),
            Self::BigInt(v) => write!(f, "{v}"),
            Self::Float(v) => write!(f, "{v}"),
            Self::Numeric(v) => write!(f, "{v}"),
            Self::Text(s) => f.write_str(s),
            Self::Bytes(b) => {
                f.write_str("\\x")?;
                for byte in b {
                    write!(f, "{byte:02x}")?;
                }
                Ok(())
            }
            Self::Temporal(t) => write!(f, "{t}"),
            Self::Uuid(u) => write!(f, "{u}"),
            Self::Jsonb(j) => write!(f, "{j}"),
            Self::Vector(v) => write!(f, "{v}"),
        }
    }
}

/// Casts `value` to `target` following SQL coercion and validation rules.
pub fn cast_value(value: &TypedValue, target: &ColumnType) -> Result<TypedValue> {
    if matches!(value, TypedValue::Null) || matches!(target, ColumnType::Null) {
        return Ok(TypedValue::Null);
    }
    if matches!(target, ColumnType::Unknown) {
        return Ok(value.clone());
    }

    match (value, target) {
        // Exact identity matches
        (TypedValue::Boolean(_), ColumnType::Boolean)
        | (TypedValue::Int(_), ColumnType::Int)
        | (TypedValue::BigInt(_), ColumnType::BigInt)
        | (TypedValue::Float(_), ColumnType::Float)
        | (TypedValue::Numeric(_), ColumnType::Numeric)
        | (TypedValue::Text(_), ColumnType::Text)
        | (TypedValue::Bytes(_), ColumnType::Bytes)
        | (TypedValue::Uuid(_), ColumnType::Uuid)
        | (TypedValue::Jsonb(_), ColumnType::Json) => Ok(value.clone()),

        (TypedValue::Vector(v), ColumnType::Vector(expected)) => {
            if let Some(dim) = expected {
                v.validate_dim(*dim)?;
            }
            Ok(TypedValue::Vector(v.clone()))
        }

        // Everything casts to Text via Display
        (other, ColumnType::Text) => Ok(TypedValue::Text(other.to_string())),

        // Numeric casts
        (TypedValue::Int(v), ColumnType::BigInt) => Ok(TypedValue::BigInt(i64::from(*v))),
        (TypedValue::Int(v), ColumnType::Float) => Ok(TypedValue::Float(f64::from(*v))),
        (TypedValue::Int(v), ColumnType::Numeric) => {
            Ok(TypedValue::Numeric(Numeric::from_i64(i64::from(*v))))
        }
        (TypedValue::Int(v), ColumnType::Boolean) => Ok(TypedValue::Boolean(*v != 0)),

        (TypedValue::BigInt(v), ColumnType::Int) => {
            let n = i32::try_from(*v)
                .map_err(|_| data_exception(format!("integer out of range: {v}")))?;
            Ok(TypedValue::Int(n))
        }
        (TypedValue::BigInt(v), ColumnType::Float) => Ok(TypedValue::Float(*v as f64)),
        (TypedValue::BigInt(v), ColumnType::Numeric) => {
            Ok(TypedValue::Numeric(Numeric::from_i64(*v)))
        }
        (TypedValue::BigInt(v), ColumnType::Boolean) => Ok(TypedValue::Boolean(*v != 0)),

        (TypedValue::Float(v), ColumnType::Int) => {
            if !v.is_finite() || *v < f64::from(i32::MIN) || *v > f64::from(i32::MAX) {
                return Err(data_exception(format!("integer out of range: {v}")));
            }
            Ok(TypedValue::Int(v.round() as i32))
        }
        (TypedValue::Float(v), ColumnType::BigInt) => {
            if !v.is_finite() || *v < i64::MIN as f64 || *v > i64::MAX as f64 {
                return Err(data_exception(format!("bigint out of range: {v}")));
            }
            Ok(TypedValue::BigInt(v.round() as i64))
        }
        (TypedValue::Float(v), ColumnType::Numeric) => {
            if !v.is_finite() {
                return Err(data_exception(format!(
                    "cannot cast non-finite float {v} to numeric"
                )));
            }
            Ok(TypedValue::Numeric(Numeric::parse(&format!("{v}"))?))
        }

        (TypedValue::Numeric(n), ColumnType::Float) => Ok(TypedValue::Float(n.to_f64())),
        (TypedValue::Numeric(n), ColumnType::BigInt) => {
            let rounded = n.rescale(0)?;
            let v = i64::try_from(rounded.mantissa())
                .map_err(|_| data_exception(format!("bigint out of range: {n}")))?;
            Ok(TypedValue::BigInt(v))
        }
        (TypedValue::Numeric(n), ColumnType::Int) => {
            let rounded = n.rescale(0)?;
            let v = i32::try_from(rounded.mantissa())
                .map_err(|_| data_exception(format!("integer out of range: {n}")))?;
            Ok(TypedValue::Int(v))
        }

        // Boolean -> Int / BigInt
        (TypedValue::Boolean(b), ColumnType::Int) => Ok(TypedValue::Int(i32::from(*b))),
        (TypedValue::Boolean(b), ColumnType::BigInt) => Ok(TypedValue::BigInt(i64::from(*b))),

        // Temporal casts
        (TypedValue::Temporal(TemporalValue::Date(d)), ColumnType::Date) => {
            Ok(TypedValue::Temporal(TemporalValue::Date(*d)))
        }
        (TypedValue::Temporal(TemporalValue::Date(d)), ColumnType::Timestamp) => {
            let us = i64::from(*d)
                .checked_mul(MICROS_PER_DAY)
                .ok_or_else(|| data_exception("timestamp out of range"))?;
            Ok(TypedValue::Temporal(TemporalValue::Timestamp(us)))
        }
        (
            TypedValue::Temporal(TemporalValue::Timestamp(us) | TemporalValue::TimestampTz(us)),
            ColumnType::Date,
        ) => Ok(TypedValue::Temporal(TemporalValue::Date(
            us.div_euclid(MICROS_PER_DAY) as i32,
        ))),
        (TypedValue::Temporal(t), ColumnType::Timestamp) => Ok(TypedValue::Temporal(*t)),

        // Bytes <-> Uuid
        (TypedValue::Bytes(b), ColumnType::Uuid) => {
            let arr: [u8; 16] = b
                .as_slice()
                .try_into()
                .map_err(|_| invalid_input("UUID requires exactly 16 bytes"))?;
            Ok(TypedValue::Uuid(UuidValue::from_bytes(arr)))
        }
        (TypedValue::Uuid(u), ColumnType::Bytes) => Ok(TypedValue::Bytes(u.as_bytes().to_vec())),

        // Text parsing casts
        (TypedValue::Text(s), ColumnType::Boolean) => {
            match s.trim().to_ascii_lowercase().as_str() {
                "true" | "t" | "1" | "yes" | "y" | "on" => Ok(TypedValue::Boolean(true)),
                "false" | "f" | "0" | "no" | "n" | "off" => Ok(TypedValue::Boolean(false)),
                _ => Err(invalid_input(format!(
                    "invalid input syntax for type boolean: '{s}'"
                ))),
            }
        }
        (TypedValue::Text(s), ColumnType::Int) => {
            let v: i32 = s
                .trim()
                .parse()
                .map_err(|_| invalid_input(format!("invalid input syntax for integer: '{s}'")))?;
            Ok(TypedValue::Int(v))
        }
        (TypedValue::Text(s), ColumnType::BigInt) => {
            let v: i64 = s
                .trim()
                .parse()
                .map_err(|_| invalid_input(format!("invalid input syntax for bigint: '{s}'")))?;
            Ok(TypedValue::BigInt(v))
        }
        (TypedValue::Text(s), ColumnType::Float) => {
            let v: f64 = s.trim().parse().map_err(|_| {
                invalid_input(format!("invalid input syntax for double precision: '{s}'"))
            })?;
            Ok(TypedValue::Float(v))
        }
        (TypedValue::Text(s), ColumnType::Numeric) => Ok(TypedValue::Numeric(Numeric::parse(s)?)),
        (TypedValue::Text(s), ColumnType::Date) => {
            Ok(TypedValue::Temporal(TemporalValue::parse_date(s)?))
        }
        (TypedValue::Text(s), ColumnType::Timestamp) => {
            Ok(TypedValue::Temporal(TemporalValue::from_iso8601(s)?))
        }
        (TypedValue::Text(s), ColumnType::Uuid) => Ok(TypedValue::Uuid(UuidValue::parse(s)?)),
        (TypedValue::Text(s), ColumnType::Json) => Ok(TypedValue::Jsonb(JsonbValue::parse(s)?)),
        (TypedValue::Text(s), ColumnType::Bytes) => Ok(TypedValue::Bytes(s.as_bytes().to_vec())),
        (TypedValue::Text(s), ColumnType::Vector(expected)) => {
            let v = VectorValue::parse(s)?;
            if let Some(dim) = expected {
                v.validate_dim(*dim)?;
            }
            Ok(TypedValue::Vector(v))
        }

        _ => Err(invalid_input(format!(
            "cannot cast value of type {} to {}",
            value.column_type(),
            target
        ))),
    }
}

// Copyright (c) 2026 Ricardo Olsen / DSC Systems. All rights reserved.
// Source-available under the DSC Systems Source-Available License; see LICENSE.

//! Builders for the monitor-direction ASDUs: what a protection device sends.

use crate::asdu::{TimeZone, VariableStruct};
use crate::cs103::asdu::{
    Asdu, Cause, IdentificationInfo, MeasurandsInfo, TimeTaggedInfo, TimeTaggedMeasurandsInfo,
    TypeId, vsq_one,
};
use crate::cs103::elements::{Measurand, cp32time2a_tag, fun};
use crate::error::{Error, Result};

/// The number of values an ASDU 3 can carry.
pub const MEASURANDS_I_MAX: usize = 4;
/// The number of values an ASDU 9 can carry.
pub const MEASURANDS_II_MAX: usize = 9;

const MEASURAND_MIN: i16 = -4096;
const MEASURAND_MAX: i16 = 4095;
const IDENT_TEXT_LEN: usize = 8;
const IDENT_EXTRA_LEN: usize = 4;

impl Measurand {
    /// Convert a fraction of full scale, in `[-1, 1)`, to a measurand.
    ///
    /// A value outside that range is limited to it and flagged as overflow;
    /// NaN is flagged as invalid.
    pub fn from_f64(v: f64) -> Measurand {
        if v.is_nan() {
            return Measurand {
                invalid: true,
                ..Default::default()
            };
        }
        let r = (v * 4096.0).round();
        let (val, overflow) = if r > f64::from(MEASURAND_MAX) {
            // Full scale itself is one step past the largest value: that is
            // rounding, not an overflow.
            (MEASURAND_MAX, v > 1.0)
        } else if r < f64::from(MEASURAND_MIN) {
            (MEASURAND_MIN, true)
        } else {
            (r as i16, false)
        };
        Measurand {
            val,
            overflow,
            invalid: false,
        }
    }
}

impl Asdu {
    /// Build ASDU 1 (time-tagged message). The relative time and fault number
    /// are not carried by this type. A `None` time is sent as invalid.
    pub fn time_tagged(
        common_addr: u8,
        cause: Cause,
        info: &TimeTaggedInfo,
        zone: TimeZone,
    ) -> Asdu {
        let mut a =
            Asdu::new(TypeId::TIME_TAGGED, vsq_one(), cause, common_addr).with_time_zone(zone);
        a.append(&[info.fun, info.inf, info.dpi.value()])
            .append(&cp32time2a_tag(info.time, info.time_flags, zone))
            .append(&[info.sin]);
        a
    }

    /// Build ASDU 2 (time-tagged message with relative time), used for the
    /// events of a fault. A `None` time is sent as invalid.
    pub fn time_tagged_rel(
        common_addr: u8,
        cause: Cause,
        info: &TimeTaggedInfo,
        zone: TimeZone,
    ) -> Asdu {
        let mut a =
            Asdu::new(TypeId::TIME_TAGGED_REL, vsq_one(), cause, common_addr).with_time_zone(zone);
        a.append(&[info.fun, info.inf, info.dpi.value()])
            .append(&info.relative_time.to_le_bytes())
            .append(&info.fault_number.to_le_bytes())
            .append(&cp32time2a_tag(info.time, info.time_flags, zone))
            .append(&[info.sin]);
        a
    }

    /// Build ASDU 3 ([`TypeId::MEASURANDS_I`], up to four values) or ASDU 9
    /// ([`TypeId::MEASURANDS_II`], up to nine).
    pub fn measurands(
        type_id: TypeId,
        common_addr: u8,
        cause: Cause,
        info: &MeasurandsInfo,
    ) -> Result<Asdu> {
        let limit = match type_id {
            TypeId::MEASURANDS_I => MEASURANDS_I_MAX,
            TypeId::MEASURANDS_II => MEASURANDS_II_MAX,
            _ => return Err(Error::TypeIdNotMatch),
        };
        let n = info.values.len();
        if n == 0 || n > limit {
            return Err(Error::MeasurandCount);
        }
        // Unlike the other types, measurands are sent with SQ=0, although one
        // FUN and INF covers all of them. Masters refuse them otherwise.
        let variable = VariableStruct {
            number: n as u8,
            is_sequence: false,
        };
        let mut a = Asdu::new(type_id, variable, cause, common_addr);
        a.append(&[info.fun, info.inf]);
        for m in &info.values {
            if !(MEASURAND_MIN..=MEASURAND_MAX).contains(&m.val) {
                return Err(Error::MeasurandRange);
            }
            a.append(&m.value().to_le_bytes());
        }
        Ok(a)
    }

    /// Build ASDU 4 (time-tagged measurands with relative time), which carries
    /// the fault location. A `None` time is sent as invalid.
    pub fn time_tagged_measurands(
        common_addr: u8,
        cause: Cause,
        info: &TimeTaggedMeasurandsInfo,
        zone: TimeZone,
    ) -> Asdu {
        let mut a = Asdu::new(
            TypeId::TIME_TAGGED_MEASURANDS,
            vsq_one(),
            cause,
            common_addr,
        )
        .with_time_zone(zone);
        a.append(&[info.fun, info.inf])
            .append(&info.value.to_le_bytes())
            .append(&info.relative_time.to_le_bytes())
            .append(&info.fault_number.to_le_bytes())
            .append(&cp32time2a_tag(info.time, info.time_flags, zone));
        a
    }

    /// Build ASDU 5 (identification message). The text is padded with spaces
    /// to eight characters and `extra` with zeros to four octets.
    pub fn identification(
        common_addr: u8,
        cause: Cause,
        info: &IdentificationInfo,
    ) -> Result<Asdu> {
        if info.ascii.len() > IDENT_TEXT_LEN
            || info.extra.len() > IDENT_EXTRA_LEN
            || !info.ascii.is_ascii()
        {
            return Err(Error::Identification);
        }
        let mut text = [b' '; IDENT_TEXT_LEN];
        text[..info.ascii.len()].copy_from_slice(info.ascii.as_bytes());
        let mut extra = [0u8; IDENT_EXTRA_LEN];
        extra[..info.extra.len()].copy_from_slice(&info.extra);

        let mut a = Asdu::new(TypeId::IDENTIFICATION, vsq_one(), cause, common_addr);
        a.append(&[info.fun, info.inf, info.col])
            .append(&text)
            .append(&extra);
        Ok(a)
    }

    /// Build ASDU 8 (termination of general interrogation) with the scan number
    /// of the request it completes.
    pub fn gi_termination(common_addr: u8, scn: u8) -> Asdu {
        let mut a = Asdu::new(
            TypeId::GI_TERMINATION,
            vsq_one(),
            Cause::GI_TERMINATION,
            common_addr,
        );
        a.append(&[fun::GLOBAL, 0, scn]);
        a
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone as _, Utc};

    use super::*;
    use crate::cs103::elements::Dpi;

    #[test]
    fn monitor_asdus_have_the_wire_layout() {
        let info = TimeTaggedInfo {
            fun: 160,
            inf: 18,
            dpi: Dpi::On,
            time: Some(Utc.with_ymd_and_hms(2026, 3, 1, 12, 34, 56).unwrap()),
            sin: 7,
            ..Default::default()
        };
        let a = Asdu::time_tagged(3, Cause::SPONTANEOUS, &info, TimeZone::Utc);
        assert_eq!(
            a.marshal_binary().unwrap(),
            [1, 0x81, 1, 3, 160, 18, 2, 0xC0, 0xDA, 34, 12, 7]
        );
        let rel = TimeTaggedInfo {
            relative_time: 0x0201,
            fault_number: 0x0403,
            time: None,
            ..info
        };
        let a = Asdu::time_tagged_rel(3, Cause::SPONTANEOUS, &rel, TimeZone::Utc);
        assert_eq!(
            a.marshal_binary().unwrap(),
            [2, 0x81, 1, 3, 160, 18, 2, 1, 2, 3, 4, 0, 0, 0x80, 0, 7]
        );
        assert_eq!(
            Asdu::gi_termination(3, 5).marshal_binary().unwrap(),
            [8, 0x81, 10, 3, 255, 0, 5]
        );
    }

    #[test]
    fn measurands_round_trip_with_sq_clear() {
        let info = MeasurandsInfo {
            fun: 160,
            inf: 148,
            values: vec![Measurand::from_f64(0.5), Measurand::from_f64(-0.25)],
        };
        let a = Asdu::measurands(TypeId::MEASURANDS_II, 3, Cause::CYCLIC, &info).unwrap();
        let raw = a.marshal_binary().unwrap();
        assert_eq!(raw[1], 2);
        assert_eq!(
            Asdu::unmarshal_binary(&raw).unwrap().get_measurands(),
            Ok(info)
        );
    }

    #[test]
    fn what_does_not_fit_is_refused() {
        let info = |n, val| MeasurandsInfo {
            values: vec![
                Measurand {
                    val,
                    ..Default::default()
                };
                n
            ],
            ..Default::default()
        };
        for (n, val, want) in [
            (0, 0, Error::MeasurandCount),
            (5, 0, Error::MeasurandCount),
            (1, 4096, Error::MeasurandRange),
        ] {
            let r = Asdu::measurands(TypeId::MEASURANDS_I, 3, Cause::CYCLIC, &info(n, val));
            assert_eq!(r, Err(want));
        }
        let long = IdentificationInfo {
            ascii: "NINE CHAR".into(),
            ..Default::default()
        };
        assert_eq!(
            Asdu::identification(3, Cause::RESET_CU, &long),
            Err(Error::Identification)
        );
    }

    #[test]
    fn fractions_outside_full_scale_are_limited_and_flagged() {
        assert!(!Measurand::from_f64(1.0).overflow);
        assert!(Measurand::from_f64(1.1).overflow);
        assert_eq!(Measurand::from_f64(-2.0).val, -4096);
        assert!(Measurand::from_f64(f64::NAN).invalid);
    }
}

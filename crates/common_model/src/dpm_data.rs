use std::fmt;

use crate::Ts;

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct DpmSelection {
    pub ts: Ts,
    #[serde(default)]
    pub power: Option<u32>,
    #[serde(default)]
    pub voltage: Option<u16>,
}

impl fmt::Display for DpmSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Absent fields print as `-`, not NaN or a real-looking 0 V.
        let power = self.power.map_or(String::from("-"), |v| {
            format!("{:.3} kW", v as f64 / 1_000.0)
        });
        let voltage = self.voltage.map_or(String::from("-"), |v| format!("{v} V"));
        f.write_fmt(format_args!(
            "ts: {}, power: {}, L1: {}",
            self.ts.to_utc().with_timezone(&chrono::Local),
            power,
            voltage,
        ))
    }
}

#[cfg(feature = "server")]
pub mod server {
    use super::*;

    /// DPM power rounding step from which to report a difference when computing Eq
    const DPM_POWER_DIFF_STEP: u32 = 500;

    fn dpm_power_eq(lhs: u32, rhs: u32) -> bool {
        ((lhs + DPM_POWER_DIFF_STEP / 2) / DPM_POWER_DIFF_STEP)
            == ((rhs + DPM_POWER_DIFF_STEP / 2) / DPM_POWER_DIFF_STEP)
    }

    /// Log-dedup equality, not full sample equality: `ts` is ignored, power
    /// is compared in 500 W steps, and voltage is compared exactly.
    impl std::cmp::PartialEq for DpmSelection {
        #[allow(clippy::eq_op)]
        fn eq(&self, other: &Self) -> bool {
            Option::zip(self.power, other.power).is_none_or(|(s, o)| dpm_power_eq(s, o))
                && Option::zip(self.voltage, other.voltage).is_none_or(|(s, o)| s == o)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn dpm_eq() {
            assert!(dpm_power_eq(10, 240));
            assert!(dpm_power_eq(250, 490));
            assert!(dpm_power_eq(500, 740));
            assert!(!dpm_power_eq(240, 490));
            assert!(!dpm_power_eq(500, 760));
        }

        #[test]
        fn dpm_selection_eq() {
            // Eq
            assert_eq!(
                DpmSelection {
                    ts: Ts::now(),
                    power: Some(240),
                    voltage: Some(230),
                },
                DpmSelection {
                    ts: Ts::now(),
                    power: Some(50),
                    voltage: Some(230),
                },
            );

            // !Eq power
            assert_ne!(
                DpmSelection {
                    ts: Ts::now(),
                    power: Some(740),
                    voltage: Some(230),
                },
                DpmSelection {
                    ts: Ts::now(),
                    power: Some(760),
                    voltage: Some(230),
                },
            );
        }
    }
}

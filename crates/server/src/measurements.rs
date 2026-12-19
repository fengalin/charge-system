// `MeterValueSelection` (and its OCPP conversion helper `voltage_eq`) live in
// the shared `charge-system-common-model` crate — the EVSE's focused subset
// of the OCPP `MeterValue`, also consumed by the web app and the unix socket
// notification consumers.
use charge_system_common_model::meter_value::server::voltage_eq;
use charge_system_common_model::{DpmSelection, MeterValueSelection};
use chrono::{DateTime, Utc};

/// Meter Value Temperature observer
/// Avoids logging when temperature fluctuates between two values
#[derive(Debug, Default, Clone)]
pub struct MeterValueObserver {
    prev_meter_val: Option<MeterValueSelection>,
    prev_temp_mean: Option<f32>,
    last_voltage: Option<u16>,
}

impl MeterValueObserver {
    /// Consolidates successive meter values
    ///
    /// Some MeterValues come with voltage but no power measure,
    /// and they are usually followed by another MeterValue set
    /// containing power but no voltages.
    ///
    /// This function keep track of voltage when present and
    /// adds it to the next MeterValue set, so only the
    /// consolidated one will be selected for log.
    pub fn consolidate(&mut self, mv: &mut MeterValueSelection) {
        match (mv.voltage, mv.power) {
            (Some(voltage), None) => self.last_voltage = Some(voltage),
            (None, Some(_power)) => {
                mv.voltage = self.last_voltage.take();
            }
            _ => (),
        }
    }

    pub fn pertinent_to_user(&mut self, mv: &MeterValueSelection) -> bool {
        let Some(prev_mv) = self.prev_meter_val.take() else {
            self.prev_meter_val = Some(mv.clone());
            self.prev_temp_mean = None;
            return true;
        };

        self.prev_meter_val = Some(mv.clone());
        let temp_mean = Option::zip(prev_mv.temperature, mv.temperature)
            .map(|(prev_temp, temp)| (prev_temp as f32).midpoint(temp as f32));

        let prev_temp_mean = std::mem::replace(&mut self.prev_temp_mean, temp_mean);

        if (prev_mv.energy.is_none() && mv.energy.is_some())
            || Option::zip(prev_mv.energy, mv.energy).is_some_and(|(s, o)| s != o)
            || (prev_mv.power.is_none() && mv.power.is_some())
            || Option::zip(prev_mv.power, mv.power).is_some_and(|(s, o)| s != o)
            || (self.last_voltage.is_none() && mv.voltage.is_some())
            || Option::zip(self.last_voltage, mv.voltage).is_some_and(|(s, o)| !voltage_eq(s, o))
        {
            return true;
        }

        if let Some(prev_temp) = prev_mv.temperature
            && let Some(temp) = mv.temperature
            && prev_temp == temp
        {
            // all the same
            false
        } else if let Some(prev_temp_mean) = prev_temp_mean
            && let Some(temp_mean) = temp_mean
            && prev_temp_mean == temp_mean
        {
            // all the same
            false
        } else {
            // evolving temperature or undefined / defined
            true
        }
    }
}

#[derive(Debug, serde::Deserialize, serde::Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SampledValue {
    pub context: String,
    pub format: String,
    pub location: String,
    pub measurand: String,
    pub unit: String,
    pub value: String,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
}

#[derive(Debug, serde::Deserialize, serde::Serialize, Eq, PartialEq)]
pub struct Dpm {
    #[serde(rename = "DPM")]
    pub data: DpmData,
}

impl TryFrom<Dpm> for DpmSelection {
    type Error = chrono::ParseError;

    fn try_from(dpm: Dpm) -> Result<Self, Self::Error> {
        // A DPM sample belongs to the mains counter's clock. Never substitute
        // the server clock for a malformed device timestamp: that would put
        // the sample at a false position in the sorted metric history.
        let ts = dpm.data.timestamp.parse::<DateTime<Utc>>()?;
        let mut this = DpmSelection {
            ts: ts.into(),
            ..Default::default()
        };

        for sv in dpm.data.sampled_value.iter() {
            match sv.measurand.as_str() {
                "Power.Active.Import" => this.power = sv.value.parse::<u32>().ok(),
                // Keep the single-phase installation's L1 reading (or an
                // unphased reading); never let L2/L3 overwrite it.
                "Voltage" if sv.phase.as_deref().is_none_or(|phase| phase == "L1") => {
                    this.voltage = sv.value.parse::<u16>().ok();
                }
                _ => (),
            }
        }

        Ok(this)
    }
}

#[derive(Debug, serde::Deserialize, serde::Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DpmData {
    pub sampled_value: Vec<SampledValue>,
    pub timestamp: String,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transaction_id: Option<i32>,
}

#[derive(Debug)]
pub struct DataTransfer {
    pub timestamp: String,
    pub transaction_id: Option<i32>,
    pub sampled_values: Vec<String>,
}

#[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
pub enum EnergyTracker {
    Increasing(u64),
    Probation(u64),
    Stationnary(u64),
    #[default]
    Unknown,
}

impl EnergyTracker {
    pub fn have_energy(&mut self, energy: u64) {
        use EnergyTracker::*;
        *self = match self {
            Increasing(v) if *v < energy => Increasing(energy),
            // FIXME add an increasing to stationnary probation
            // state before going back to stationnary?
            Increasing(_) => Stationnary(energy),
            Probation(v) if *v < energy => Increasing(energy),
            Probation(_) => Stationnary(energy),
            Stationnary(v) if *v < energy => Increasing(energy),
            Stationnary(_) => Stationnary(energy),
            Unknown => Probation(energy),
        };
    }

    pub fn current(&self) -> Option<u64> {
        use EnergyTracker::*;
        match self {
            Increasing(v) | Probation(v) | Stationnary(v) => Some(*v),
            Unknown => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use charge_system_common_model::Ts;

    #[test]
    fn deserialize_dpm_data_clock() {
        let dpm_data = "[{\"DPM\":{\"sampledValue\":[{\"context\":\"Sample.Clock\",\"format\":\"Raw\",\"location\":\"Inlet\",\"measurand\":\"Voltage\",\"phase\":\"L1\",\"unit\":\"V\",\"value\":\"234\"},{\"context\":\"Sample.Clock\",\"format\":\"Raw\",\"location\":\"Inlet\",\"measurand\":\"Voltage\",\"phase\":\"L2\",\"unit\":\"V\",\"value\":\"0\"},{\"context\":\"Sample.Clock\",\"format\":\"Raw\",\"location\":\"Inlet\",\"measurand\":\"Voltage\",\"phase\":\"L3\",\"unit\":\"V\",\"value\":\"0\"}],\"timestamp\":\"2026-08-02T14:51:15Z\"}}]";
        let dpms = serde_json::from_str::<Vec<Dpm>>(dpm_data).unwrap();
        assert_eq!(
            dpms,
            vec![Dpm {
                data: DpmData {
                    sampled_value: vec![
                        SampledValue {
                            context: "Sample.Clock".to_string(),
                            format: "Raw".to_string(),
                            location: "Inlet".to_string(),
                            measurand: "Voltage".to_string(),
                            unit: "V".to_string(),
                            value: "234".to_string(),
                            phase: Some("L1".to_string()),
                        },
                        SampledValue {
                            context: "Sample.Clock".to_string(),
                            format: "Raw".to_string(),
                            location: "Inlet".to_string(),
                            measurand: "Voltage".to_string(),
                            unit: "V".to_string(),
                            value: "0".to_string(),
                            phase: Some("L2".to_string()),
                        },
                        SampledValue {
                            context: "Sample.Clock".to_string(),
                            format: "Raw".to_string(),
                            location: "Inlet".to_string(),
                            measurand: "Voltage".to_string(),
                            unit: "V".to_string(),
                            value: "0".to_string(),
                            phase: Some("L3".to_string()),
                        }
                    ],
                    timestamp: "2026-08-02T14:51:15Z".to_string(),
                    transaction_id: None,
                },
            }]
        );
    }

    #[test]
    fn deserialize_dpm_data_periodic() {
        let dpm_data = "[{\"DPM\":{\"sampledValue\":[{\"context\":\"Sample.Periodic\",\"format\":\"Raw\",\"location\":\"Inlet\",\"measurand\":\"Energy.Active.Import.Register\",\"unit\":\"Wh\",\"value\":\"3190200\"},{\"context\":\"Sample.Periodic\",\"format\":\"Raw\",\"location\":\"Inlet\",\"measurand\":\"Power.Active.Import\",\"unit\":\"W\",\"value\":\"7525\"}],\"timestamp\":\"2026-07-31T13:31:58Z\"},\"transactionId\":1}]";
        let dpms = serde_json::from_str::<Vec<Dpm>>(dpm_data).unwrap();
        assert_eq!(
            dpms,
            vec![Dpm {
                data: DpmData {
                    sampled_value: vec![
                        SampledValue {
                            context: "Sample.Periodic".to_string(),
                            format: "Raw".to_string(),
                            location: "Inlet".to_string(),
                            measurand: "Energy.Active.Import.Register".to_string(),
                            unit: "Wh".to_string(),
                            value: "3190200".to_string(),
                            phase: None,
                        },
                        SampledValue {
                            context: "Sample.Periodic".to_string(),
                            format: "Raw".to_string(),
                            location: "Inlet".to_string(),
                            measurand: "Power.Active.Import".to_string(),
                            unit: "W".to_string(),
                            value: "7525".to_string(),
                            phase: None,
                        },
                    ],
                    timestamp: "2026-07-31T13:31:58Z".to_string(),
                    transaction_id: None,
                },
            }]
        );
    }

    #[test]
    fn dpm_selection_conversion_validates_device_timestamp() {
        let dpm = |timestamp: &str| Dpm {
            data: DpmData {
                sampled_value: vec![],
                timestamp: timestamp.to_string(),
                transaction_id: None,
            },
        };
        let valid = DpmSelection::try_from(dpm("2026-07-31T13:31:58Z")).unwrap();
        assert_eq!(
            valid.ts,
            Ts::from_utc("2026-07-31T13:31:58Z".parse().unwrap())
        );
        assert!(DpmSelection::try_from(dpm("not-a-timestamp")).is_err());
    }

    #[test]
    fn dpm_selection_conversion_keeps_l1_voltage() {
        let sampled =
            |measurand: &str, phase: Option<&str>, unit: &str, value: &str| SampledValue {
                context: "Sample.Clock".to_string(),
                format: "Raw".to_string(),
                location: "Inlet".to_string(),
                measurand: measurand.to_string(),
                unit: unit.to_string(),
                value: value.to_string(),
                phase: phase.map(str::to_string),
            };
        let dpm = Dpm {
            data: DpmData {
                sampled_value: vec![
                    sampled("Voltage", Some("L1"), "V", "234"),
                    sampled("Voltage", Some("L2"), "V", "0"),
                    sampled("Voltage", Some("L3"), "V", "0"),
                    sampled("Power.Active.Import", None, "W", "7525"),
                ],
                timestamp: "2026-08-02T14:51:15Z".to_string(),
                transaction_id: None,
            },
        };
        let selection = DpmSelection::try_from(dpm).unwrap();
        assert_eq!(selection.voltage, Some(234));
        assert_eq!(selection.power, Some(7_525));
    }

    #[test]
    fn metervalue_observer() {
        let mut mvo = MeterValueObserver::default();

        // initial
        let mut mv = MeterValueSelection {
            ts: Ts::now(),
            energy: Some(1_000),
            power: Some(100),
            voltage: Some(230),
            temperature: Some(26),
        };
        mvo.consolidate(&mut mv);
        assert!(mvo.pertinent_to_user(&mv));

        // different energy
        let mut mv = MeterValueSelection {
            ts: Ts::now(),
            energy: Some(1_100),
            power: Some(100),
            voltage: Some(230),
            temperature: Some(26),
        };
        mvo.consolidate(&mut mv);
        assert!(mvo.pertinent_to_user(&mv));

        // different power
        let mut mv = MeterValueSelection {
            ts: Ts::now(),
            energy: Some(1_100),
            power: Some(110),
            voltage: Some(230),
            temperature: Some(26),
        };
        mvo.consolidate(&mut mv);
        assert!(mvo.pertinent_to_user(&mv));

        // same as previous (no log)
        let mut mv = MeterValueSelection {
            ts: Ts::now(),
            energy: Some(1_100),
            power: Some(110),
            voltage: None,
            temperature: Some(26),
        };
        mvo.consolidate(&mut mv);
        assert!(!mvo.pertinent_to_user(&mv));

        // voltage, but no active power (no log, but consolidation on next MV)
        let mut mv = MeterValueSelection {
            ts: Ts::now(),
            energy: Some(1_100),
            power: None,
            voltage: Some(230),
            temperature: Some(26),
        };
        mvo.consolidate(&mut mv);
        assert!(!mvo.pertinent_to_user(&mv));

        // no voltage, but active power (consolidated voltage from MV and log)
        let mut mv = MeterValueSelection {
            ts: Ts::now(),
            energy: Some(1_110),
            power: Some(10),
            voltage: None,
            temperature: Some(26),
        };
        mvo.consolidate(&mut mv);
        assert_eq!(Some(230), mv.voltage);
        assert!(mvo.pertinent_to_user(&mv));

        // different voltage step, no active power (no log, but consolidation on next MV)
        let mut mv = MeterValueSelection {
            ts: Ts::now(),
            energy: Some(1_110),
            power: None,
            voltage: Some(232),
            temperature: None,
        };
        mvo.consolidate(&mut mv);
        assert!(mvo.pertinent_to_user(&mv));

        // no voltage, but active power (consolidated voltage from MV and log)
        let mut mv = MeterValueSelection {
            ts: Ts::now(),
            energy: Some(1_110),
            power: Some(10),
            voltage: None,
            temperature: Some(26),
        };
        mvo.consolidate(&mut mv);
        assert_eq!(Some(232), mv.voltage);
        assert!(mvo.pertinent_to_user(&mv));

        // same as previous, different temperature (log)
        let mut mv = MeterValueSelection {
            ts: Ts::now(),
            energy: Some(1_110),
            power: Some(110),
            voltage: Some(232),
            temperature: Some(27),
        };
        mvo.consolidate(&mut mv);
        assert!(mvo.pertinent_to_user(&mv));

        // same as previous, fluctuating temperature (no log)
        let mut mv = MeterValueSelection {
            ts: Ts::now(),
            energy: Some(1_110),
            power: Some(110),
            voltage: None,
            temperature: Some(26),
        };
        mvo.consolidate(&mut mv);
        assert!(!mvo.pertinent_to_user(&mv));

        // same as previous, fluctuating temperature again (no log)
        let mut mv = MeterValueSelection {
            ts: Ts::now(),
            energy: Some(1_110),
            power: Some(110),
            voltage: None,
            temperature: Some(27),
        };
        mvo.consolidate(&mut mv);
        assert!(!mvo.pertinent_to_user(&mv));

        // same as previous, raising temperature (log)
        let mut mv = MeterValueSelection {
            ts: Ts::now(),
            energy: Some(1_110),
            power: Some(110),
            voltage: None,
            temperature: Some(28),
        };
        mvo.consolidate(&mut mv);
        assert!(mvo.pertinent_to_user(&mv));
    }

    #[test]
    fn energy_tracker() {
        use EnergyTracker::*;

        // probation to stationnary
        let mut tracker = EnergyTracker::default();
        assert_eq!(tracker, Unknown);

        let mut energy = 100;
        tracker.have_energy(energy);
        assert_eq!(tracker, Probation(energy));

        tracker.have_energy(energy);
        assert_eq!(tracker, Stationnary(energy));
        tracker.have_energy(energy);
        assert_eq!(tracker, Stationnary(energy));

        energy += 10;
        tracker.have_energy(energy);
        assert_eq!(tracker, Increasing(energy));

        energy += 10;
        tracker.have_energy(energy);
        assert_eq!(tracker, Increasing(energy));

        tracker.have_energy(energy);
        assert_eq!(tracker, Stationnary(energy));

        energy += 10;
        tracker.have_energy(energy);
        assert_eq!(tracker, Increasing(energy));

        // probation to increasing
        let mut tracker = EnergyTracker::default();
        assert_eq!(tracker, Unknown);

        let mut energy = 100;
        tracker.have_energy(energy);
        assert_eq!(tracker, Probation(energy));

        energy += 10;
        tracker.have_energy(energy);
        assert_eq!(tracker, Increasing(energy));
    }
}

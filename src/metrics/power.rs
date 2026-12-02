//! Power readings: pure conversions from energy counters and battery rates to watts.
//!
//! Windows publishes the processor's RAPL energy counters through its Energy Metering Interface
//! (EMI) as the performance counter set `\Energy Meter(*)`, readable without elevation: for each
//! channel a cumulative `Energy` in picowatt-hours and the `Time` of that reading in
//! milliseconds. Channels are named `RAPL_Package<N>_<rail>` (`PKG` the package, `PP0` its cores,
//! `PP1` its graphics, `DRAM` memory, `PSYS` the platform where firmware exposes it). `_Total`
//! adds every channel up, counting the cores and graphics twice as they are part of the package,
//! so it is left out. A rail whose energy reads 0 is not metered on this machine (this laptop's
//! DRAM rail) and counts as absent, not idle.
//!
//! Built on every OS, so the arithmetic is tested everywhere; only the Windows backend feeds it.

use super::PowerSample;
use std::collections::HashMap;

/// Above this a figure is a glitch (a counter read mid-reset), not a reading.
const MAX_W: f64 = 10_000.0;
/// Reads in a row a channel whose meter has not moved keeps its last figure: the meter may update
/// less often than a fast sampling rate asks.
const HOLD_READS: u8 = 3;
/// Watts from a picowatt-hour delta over a millisecond delta: 1 pWh = 3.6e-9 J, 1 ms = 1e-3 s.
const PWH_PER_MS_TO_W: f64 = 3.6e-6;

/// What an energy-meter channel measures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rail {
    Package,
    Cores,
    Graphics,
    Dram,
    System,
}

/// The rail of an EMI channel by its name's last part (`RAPL_Package0_PP0` is the cores); None
/// for a name of no known rail, which is then listed by name and never guessed into one.
pub fn emi_rail(name: &str) -> Option<Rail> {
    if !name.to_ascii_uppercase().starts_with("RAPL_") {
        return None;
    }
    match name.rsplit('_').next()?.to_ascii_uppercase().as_str() {
        "PKG" => Some(Rail::Package),
        "PP0" => Some(Rail::Cores),
        "PP1" => Some(Rail::Graphics),
        "DRAM" => Some(Rail::Dram),
        "PSYS" => Some(Rail::System),
        _ => None,
    }
}

/// One channel's power over the last interval.
#[derive(Clone, Debug, PartialEq)]
pub struct Channel {
    pub name: String,
    pub watts: f32,
    /// Energy it used since the meter started, in watt-hours.
    pub wh: f64,
}

#[derive(Clone, Copy, Debug)]
struct Chan {
    /// The last reading: picowatt-hours and milliseconds.
    energy: f64,
    time: f64,
    watts: Option<f64>,
    /// Reads in a row the meter did not move.
    held: u8,
    wh: f64,
}

/// Watts of each channel from successive readings of its cumulative counters.
#[derive(Debug, Default)]
pub struct EnergyMeter {
    chans: HashMap<String, Chan>,
}

impl EnergyMeter {
    /// Takes one reading of the `Energy` (pWh) and `Time` (ms) counters, by instance, and returns
    /// each channel's watts since the reading before. A channel has a figure from its second
    /// reading on; one that went back (a reset or wrap) starts over without a figure.
    pub fn update(&mut self, energy: &[(String, f64)], time: &[(String, f64)]) -> Vec<Channel> {
        let mut out = Vec::new();
        let mut seen = Vec::new();
        for (name, e) in energy {
            // `_Total` double-counts; a channel at 0 is not metered.
            if name.starts_with('_') || !e.is_finite() || *e <= 0.0 {
                continue;
            }
            let Some(t) = time.iter().find(|(n, _)| n == name).map(|(_, t)| *t).filter(|t| t.is_finite() && *t > 0.0) else { continue };
            seen.push(name.as_str());
            let Some(c) = self.chans.get_mut(name) else {
                self.chans.insert(name.clone(), Chan { energy: *e, time: t, watts: None, held: 0, wh: 0.0 });
                continue;
            };
            let (de, dt) = (e - c.energy, t - c.time);
            if dt > 0.0 && de >= 0.0 {
                let w = de * PWH_PER_MS_TO_W / dt;
                c.watts = (w <= MAX_W).then_some(w);
                c.held = 0;
                if c.watts.is_some() {
                    c.wh += de * 1e-12;
                }
                (c.energy, c.time) = (*e, t);
            } else if dt == 0.0 && de == 0.0 {
                // Not updated since the last read: the last figure stands for a few reads.
                c.held = c.held.saturating_add(1);
                if c.held > HOLD_READS {
                    c.watts = None;
                }
            } else {
                *c = Chan { energy: *e, time: t, watts: None, held: 0, wh: c.wh };
            }
            if let Some(w) = c.watts {
                out.push(Channel { name: name.clone(), watts: w as f32, wh: c.wh });
            }
        }
        self.chans.retain(|n, _| seen.contains(&n.as_str()));
        out
    }
}

fn add(slot: &mut Option<f32>, w: f32) {
    *slot = Some(slot.unwrap_or(0.0) + w);
}

/// Fills the rails of `p` from the meter's channels: each rail summed over sockets, channels of
/// no known rail listed by name.
pub fn apply_channels(p: &mut PowerSample, channels: &[Channel]) {
    for c in channels {
        match emi_rail(&c.name) {
            Some(Rail::Package) => {
                add(&mut p.package_w, c.watts);
                p.package_wh = Some(p.package_wh.unwrap_or(0.0) + c.wh);
            }
            Some(Rail::Cores) => add(&mut p.cores_w, c.watts),
            Some(Rail::Graphics) => add(&mut p.graphics_w, c.watts),
            Some(Rail::Dram) => add(&mut p.dram_w, c.watts),
            Some(Rail::System) => {
                add(&mut p.system_w, c.watts);
                p.system_source = Some("platform (PSYS)");
            }
            None => p.other.push((c.name.clone(), c.watts)),
        }
    }
}

/// `BATTERY_UNKNOWN_RATE`: the battery driver has no rate to report.
const BATTERY_UNKNOWN_RATE: u32 = 0x8000_0000;

/// The battery's rate in watts from `SYSTEM_BATTERY_STATE::Rate`, milliwatts as a signed number
/// in an unsigned field: positive while charging, negative while discharging. None while the
/// driver reports none or a figure no battery gives.
pub fn battery_watts(rate: u32) -> Option<f32> {
    if rate == BATTERY_UNKNOWN_RATE {
        return None;
    }
    let mw = rate as i32;
    (mw.unsigned_abs() <= 10_000_000).then_some(mw as f32 / 1000.0)
}

/// Sets the battery's rate on `p` and, while the battery runs the machine (discharging) and no
/// platform channel measures it, the machine's power from it.
pub fn apply_battery(p: &mut PowerSample, watts: Option<f32>, discharging: bool) {
    p.battery_w = watts;
    if p.system_w.is_none() && discharging {
        if let Some(w) = watts.filter(|w| *w < 0.0) {
            p.system_w = Some(-w);
            p.system_source = Some("battery discharge");
        }
    }
}

/// Top of an axis that shows values up to `peak` (watts, faults per second): four quarter steps
/// of 1, 2, 2.5 or 5 times a power of ten, at least 4.
pub fn axis_ceiling(peak: f32) -> f32 {
    let quarter = if peak.is_finite() { (peak / 4.0).max(1.0) } else { 1.0 };
    let mag = 10f32.powf(quarter.log10().floor());
    let step = [1.0, 2.0, 2.5, 5.0, 10.0].into_iter().map(|m| m * mag).find(|q| *q >= quarter * 0.9999).unwrap_or(quarter);
    step * 4.0
}

/// An axis figure: "40", "7.5"; whole numbers without decimals.
pub fn short_num(v: f32) -> String {
    if (v - v.round()).abs() < 0.05 {
        format!("{v:.0}")
    } else {
        format!("{v:.1}")
    }
}

/// "24.6 W", "0.8 W", "120 W".
pub fn watts_text(w: f32) -> String {
    if w.abs() >= 100.0 {
        format!("{w:.0} W")
    } else {
        format!("{w:.1} W")
    }
}

/// "12.3 Wh", "850 mWh".
pub fn energy_text(wh: f64) -> String {
    if wh < 1.0 {
        format!("{:.0} mWh", wh * 1000.0)
    } else if wh < 100.0 {
        format!("{wh:.1} Wh")
    } else {
        format!("{wh:.0} Wh")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(pairs: &[(&str, f64)]) -> Vec<(String, f64)> {
        pairs.iter().map(|(n, v)| (n.to_string(), *v)).collect()
    }

    #[test]
    fn channel_names_map_to_rails() {
        assert_eq!(emi_rail("RAPL_Package0_PKG"), Some(Rail::Package));
        assert_eq!(emi_rail("rapl_package0_pp0"), Some(Rail::Cores), "Get-Counter writes them in lower case");
        assert_eq!(emi_rail("RAPL_Package1_PP1"), Some(Rail::Graphics));
        assert_eq!(emi_rail("RAPL_Package0_DRAM"), Some(Rail::Dram));
        assert_eq!(emi_rail("RAPL_Package0_PSYS"), Some(Rail::System));
        assert_eq!(emi_rail("_Total"), None);
        assert_eq!(emi_rail("CPU_CLUSTER_PKG"), None, "another vendor's channel is not guessed into a rail");
        assert_eq!(emi_rail("RAPL_Package0_XYZ"), None);
    }

    /// The figures measured on an i9-13900H laptop: 24.6 W package from one-second readings.
    #[test]
    fn watts_come_from_energy_over_time() {
        let mut m = EnergyMeter::default();
        let names = ["RAPL_Package0_PKG", "RAPL_Package0_PP0", "RAPL_Package0_PP1", "RAPL_Package0_DRAM", "_Total"];
        let time = |t: f64| read(&names.map(|n| (n, if n == "_Total" { 0.0 } else { t })));
        let first = m.update(&read(&[(names[0], 55_422_867_091_666.0), (names[1], 39_836_382_263_611.0), (names[2], 84_681_538_611.0), (names[3], 0.0), (names[4], 9e13)]), &time(7_407_938.0));
        assert!(first.is_empty(), "a figure needs two readings");
        // One second later: +6.833e9 pWh on the package is 24.6 W.
        let second = m.update(&read(&[(names[0], 55_429_700_425_000.0), (names[1], 39_841_259_000_000.0), (names[2], 84_687_913_611.0), (names[3], 0.0), (names[4], 9.1e13)]), &time(7_408_938.0));
        let w = |n: &str| second.iter().find(|c| c.name == n).map(|c| c.watts);
        assert!((w(names[0]).unwrap() - 24.6).abs() < 0.01, "{second:?}");
        assert!((w(names[1]).unwrap() - 17.556).abs() < 0.01);
        assert!((w(names[2]).unwrap() - 0.02295).abs() < 0.001);
        assert_eq!(w(names[3]), None, "a rail at 0 energy is not metered");
        assert_eq!(w(names[4]), None, "_Total is left out");
        let wh = second.iter().find(|c| c.name == names[0]).unwrap().wh;
        assert!((wh - 24.6 / 3600.0).abs() < 1e-5, "{wh}");
    }

    #[test]
    fn a_meter_that_did_not_move_holds_its_figure_a_few_reads() {
        let mut m = EnergyMeter::default();
        let e = |v: f64| read(&[("RAPL_Package0_PKG", v)]);
        let t = |v: f64| read(&[("RAPL_Package0_PKG", v)]);
        m.update(&e(1e12), &t(1000.0));
        assert_eq!(m.update(&e(1e12 + 2.777_777_8e9), &t(2000.0)).len(), 1, "10 W");
        for i in 0..HOLD_READS {
            let held = m.update(&e(1e12 + 2.777_777_8e9), &t(2000.0));
            assert!((held[0].watts - 10.0).abs() < 0.01, "read {i}: {held:?}");
        }
        assert!(m.update(&e(1e12 + 2.777_777_8e9), &t(2000.0)).is_empty(), "a meter stuck for longer has no figure");
        assert_eq!(m.update(&e(1e12 + 5.555_555_6e9), &t(3000.0)).len(), 1, "it moves again");
    }

    #[test]
    fn a_counter_that_goes_back_starts_over() {
        let mut m = EnergyMeter::default();
        let e = |v: f64| read(&[("RAPL_Package0_PKG", v)]);
        m.update(&e(5e12), &e(5000.0));
        assert!(m.update(&e(1e9), &e(6000.0)).is_empty(), "a reset or wrap: no figure");
        assert_eq!(m.update(&e(1e9 + 2.777_777_8e9), &e(7000.0)).len(), 1, "then 10 W again");
        assert!(m.update(&e(1e18), &e(8000.0)).is_empty(), "an absurd jump is a glitch, not 3.6 GW");
        // A channel that is gone is forgotten.
        m.update(&[], &[]);
        assert!(m.chans.is_empty());
    }

    #[test]
    fn rails_add_up_over_sockets_and_unknown_channels_are_listed() {
        let ch = |n: &str, w: f32, wh: f64| Channel { name: n.into(), watts: w, wh };
        let mut p = PowerSample::default();
        apply_channels(&mut p, &[ch("RAPL_Package0_PKG", 40.0, 1.0), ch("RAPL_Package1_PKG", 35.0, 0.5), ch("RAPL_Package0_PP0", 30.0, 0.0), ch("RAPL_Package0_PSYS", 90.0, 0.0), ch("SOC_NPU", 2.0, 0.0)]);
        assert_eq!((p.package_w, p.cores_w, p.graphics_w, p.dram_w, p.system_w), (Some(75.0), Some(30.0), None, None, Some(90.0)));
        assert_eq!(p.package_wh, Some(1.5));
        assert_eq!(p.system_source, Some("platform (PSYS)"));
        assert_eq!(p.other, vec![("SOC_NPU".to_string(), 2.0)]);
    }

    #[test]
    fn the_battery_rate_is_signed_and_runs_the_machine_while_discharging() {
        assert_eq!(battery_watts((-12_500_i32) as u32), Some(-12.5));
        assert_eq!(battery_watts(41_200), Some(41.2));
        assert_eq!(battery_watts(0), Some(0.0));
        assert_eq!(battery_watts(0x8000_0000), None, "unknown rate");
        assert_eq!(battery_watts(20_000_000), None, "20 kW is no battery");
        let mut p = PowerSample::default();
        apply_battery(&mut p, Some(-18.0), true);
        assert_eq!((p.battery_w, p.system_w, p.system_source), (Some(-18.0), Some(18.0), Some("battery discharge")));
        let mut charging = PowerSample::default();
        apply_battery(&mut charging, Some(41.2), false);
        assert_eq!((charging.battery_w, charging.system_w), (Some(41.2), None), "on the charger the battery says nothing of the machine");
        let mut psys = PowerSample { system_w: Some(25.0), system_source: Some("platform (PSYS)"), ..Default::default() };
        apply_battery(&mut psys, Some(-18.0), true);
        assert_eq!(psys.system_w, Some(25.0), "a platform channel wins");
    }

    #[test]
    fn axes_end_on_round_quarters() {
        assert_eq!(axis_ceiling(0.0), 4.0);
        assert_eq!(axis_ceiling(f32::NAN), 4.0);
        assert_eq!(axis_ceiling(3.9), 4.0);
        assert_eq!(axis_ceiling(4.1), 8.0);
        assert_eq!(axis_ceiling(9.0), 10.0);
        assert_eq!(axis_ceiling(24.6), 40.0);
        assert_eq!(axis_ceiling(41.0), 80.0);
        assert_eq!(axis_ceiling(95.0), 100.0);
        assert_eq!(axis_ceiling(180.0), 200.0);
        assert_eq!(axis_ceiling(330.0), 400.0);
    }

    #[test]
    fn figures_read_naturally() {
        assert_eq!((short_num(40.0), short_num(7.5), short_num(27.98)), ("40".into(), "7.5".into(), "28".into()));
        assert_eq!(watts_text(24.557), "24.6 W");
        assert_eq!(watts_text(120.4), "120 W");
        assert_eq!(energy_text(0.85), "850 mWh");
        assert_eq!(energy_text(12.34), "12.3 Wh");
        assert_eq!(energy_text(250.0), "250 Wh");
    }
}

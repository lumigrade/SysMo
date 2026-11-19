/* engine/jetson.rs - NVIDIA Jetson boards (Orin, Xavier): their built-in GPU,
 * temperatures and power monitors, read straight from sysfs. The engine
 * only knows desktop graphics cards, and nothing about a board's power.
 *
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

use std::fs;
use std::path::{Path, PathBuf};

/// Readings above this many °C or below -40 °C are a sensor that is off
/// (Jetsons report -256 °C for those), not a temperature.
const PLAUSIBLE_CELSIUS: std::ops::RangeInclusive<f64> = -40.0..=150.0;

/// One power monitor channel: "VDD_IN" and so on.
struct Rail {
    label: String,
    millivolts: PathBuf,
    milliamps: PathBuf,
}

/// Where a Jetson keeps its readings; found once at start.
pub struct Jetson {
    model: String,
    gpu_load: PathBuf,
    /// Thermal zone type ("tj-thermal", "gpu-thermal", ...) and its file.
    zones: Vec<(String, PathBuf)>,
    rails: Vec<Rail>,
}

/// One second of a Jetson's readings.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JetsonReadings {
    /// "NVIDIA Jetson Orin NX Engineering Reference Developer Kit".
    pub model: String,
    pub gpu_load: Option<f32>,
    pub gpu_temp: Option<f32>,
    pub cpu_temp: Option<f32>,
    /// The hottest point of the chip (its junction), else its hottest zone.
    pub chip_temp: Option<f32>,
    /// What the whole module draws (the "VDD_IN" channel), in watts.
    pub board_watts: Option<f32>,
    /// The other channels in watts, e.g. ("VDD_CPU_GPU_CV", 12.2).
    pub rails: Vec<(String, f32)>,
}

fn read_text(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let text = text.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    (!text.is_empty()).then(|| text.to_owned())
}

fn read_number(path: &Path) -> Option<f64> {
    read_text(path)?.parse().ok()
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default();
    paths.sort();
    paths
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The GPU's load file: "<...>/17000000.gpu/load" on an Orin, older boards
/// use names such as "gpu.0" or "17000000.ga10b".
fn find_gpu_load(root: &Path) -> Option<PathBuf> {
    let platform = root.join("sys/devices/platform");
    let mut dirs = entries(&platform.join("bus@0"));
    dirs.extend(entries(&platform));
    dirs.push(root.join("sys/devices/gpu.0"));
    dirs.into_iter()
        .filter(|dir| {
            let name = file_name(dir);
            name.contains("gpu") || name.contains("ga10b") || name.contains("gv11b")
        })
        .map(|dir| dir.join("load"))
        .find(|load| load.is_file())
}

impl Jetson {
    /// The board's sensors, when this is a Jetson.
    pub fn detect() -> Option<Self> {
        Self::detect_in(Path::new("/"))
    }

    fn detect_in(root: &Path) -> Option<Self> {
        let model = read_text(&root.join("proc/device-tree/model")).unwrap_or_default();
        let is_jetson = root.join("etc/nv_tegra_release").is_file() || model.contains("Jetson");
        if !is_jetson {
            return None;
        }
        let gpu_load = find_gpu_load(root)?;

        let zones = entries(&root.join("sys/class/thermal"))
            .into_iter()
            .filter(|zone| file_name(zone).starts_with("thermal_zone"))
            .filter_map(|zone| Some((read_text(&zone.join("type"))?, zone.join("temp"))))
            .collect();

        // The power monitor (an INA3221): each channel has a label, a voltage
        // and a current. "sum of shunt voltages" has no current, so it drops out.
        let mut rails = Vec::new();
        for hwmon in entries(&root.join("sys/class/hwmon")) {
            if read_text(&hwmon.join("name")).as_deref() != Some("ina3221") {
                continue;
            }
            for label_file in entries(&hwmon) {
                let name = file_name(&label_file);
                let Some(channel) = name
                    .strip_prefix("in")
                    .and_then(|rest| rest.strip_suffix("_label"))
                else {
                    continue;
                };
                let Some(label) = read_text(&label_file) else {
                    continue;
                };
                let millivolts = hwmon.join(format!("in{channel}_input"));
                let milliamps = hwmon.join(format!("curr{channel}_input"));
                if millivolts.is_file() && milliamps.is_file() {
                    rails.push(Rail {
                        label,
                        millivolts,
                        milliamps,
                    });
                }
            }
        }

        Some(Self {
            model: if model.is_empty() {
                "NVIDIA Jetson".to_owned()
            } else {
                model
            },
            gpu_load,
            zones,
            rails,
        })
    }

    pub fn read(&self) -> JetsonReadings {
        let zone = |kind: &str| -> Option<f32> {
            let (_, path) = self.zones.iter().find(|(name, _)| name == kind)?;
            celsius(path)
        };
        let hottest = self
            .zones
            .iter()
            .filter_map(|(_, path)| celsius(path))
            .reduce(f32::max);

        let mut board_watts = None;
        let mut rails = Vec::new();
        for rail in &self.rails {
            let (Some(mv), Some(ma)) =
                (read_number(&rail.millivolts), read_number(&rail.milliamps))
            else {
                continue;
            };
            let watts = (mv * ma / 1e6) as f32;
            if rail.label.eq_ignore_ascii_case("VDD_IN") {
                board_watts = Some(watts);
            } else {
                rails.push((rail.label.clone(), watts));
            }
        }

        JetsonReadings {
            model: self.model.clone(),
            // Per mille: 671 is 67.1 %.
            gpu_load: read_number(&self.gpu_load)
                .map(|permille| (permille / 10.0).clamp(0.0, 100.0) as f32),
            gpu_temp: zone("gpu-thermal"),
            cpu_temp: zone("cpu-thermal"),
            chip_temp: zone("tj-thermal").or(hottest),
            board_watts,
            rails,
        }
    }
}

/// A thermal zone's millidegrees as °C, when the sensor is on.
fn celsius(path: &Path) -> Option<f32> {
    let celsius = read_number(path)? / 1000.0;
    PLAUSIBLE_CELSIUS
        .contains(&celsius)
        .then_some(celsius as f32)
}

/// "NVIDIA Orin" for the GPU section's title, from the board's model.
pub fn gpu_name(model: &str) -> String {
    for chip in ["Orin", "Xavier", "Nano", "TX2"] {
        if model.contains(chip) {
            return format!("NVIDIA {chip}");
        }
    }
    "NVIDIA Jetson GPU".to_owned()
}

/// "Jetson Orin NX" from "NVIDIA Jetson Orin NX Engineering Reference
/// Developer Kit".
pub fn short_model(model: &str) -> String {
    let mut name = model.trim().trim_start_matches("NVIDIA ").to_owned();
    for tail in [
        " Engineering Reference Developer Kit",
        " Developer Kit",
        " Dev Kit",
    ] {
        if let Some(stripped) = name.strip_suffix(tail) {
            name = stripped.to_owned();
            break;
        }
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake sysfs tree shaped like the user's Jetson Orin NX 16GB.
    fn fake_orin() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "sysmo-jetson-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write("etc/nv_tegra_release", "# R39 (release), REVISION: 2.1\n");
        write(
            "proc/device-tree/model",
            "NVIDIA Jetson Orin NX Engineering Reference Developer Kit\0",
        );
        write("sys/devices/platform/bus@0/17000000.gpu/load", "671\n");
        for (i, (kind, temp)) in [
            ("cpu-thermal", "74531"),
            ("gpu-thermal", "74750"),
            ("cv0-thermal", "70406"),
            ("soc0-thermal", "70093"),
            ("tj-thermal", "74718"),
            ("off-thermal", "-256000"),
        ]
        .iter()
        .enumerate()
        {
            write(&format!("sys/class/thermal/thermal_zone{i}/type"), kind);
            write(&format!("sys/class/thermal/thermal_zone{i}/temp"), temp);
        }
        write("sys/class/hwmon/hwmon0/name", "pwmfan\n");
        write("sys/class/hwmon/hwmon3/name", "ina3221\n");
        for (channel, label, mv, ma) in [
            (1, "VDD_IN", "18856", Some("1256")),
            (2, "VDD_CPU_GPU_CV", "18848", Some("648")),
            (3, "VDD_SOC", "18856", Some("272")),
            (7, "sum of shunt voltages", "11840", None),
        ] {
            let dir = "sys/class/hwmon/hwmon3";
            write(&format!("{dir}/in{channel}_label"), label);
            write(&format!("{dir}/in{channel}_input"), mv);
            if let Some(ma) = ma {
                write(&format!("{dir}/curr{channel}_input"), ma);
            }
        }
        root
    }

    #[test]
    fn reads_an_orin_board() {
        let root = fake_orin();
        let jetson = Jetson::detect_in(&root).expect("not detected");
        let r = jetson.read();
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(r.gpu_load, Some(67.1));
        assert_eq!(r.chip_temp, Some(74.718));
        assert_eq!(r.gpu_temp, Some(74.75));
        assert_eq!(r.cpu_temp, Some(74.531));
        // 18.856 V × 1.256 A
        assert!(
            (r.board_watts.unwrap() - 23.683).abs() < 0.01,
            "{:?}",
            r.board_watts
        );
        let labels: Vec<&str> = r.rails.iter().map(|(label, _)| label.as_str()).collect();
        assert_eq!(labels, ["VDD_CPU_GPU_CV", "VDD_SOC"]);
        assert!((r.rails[0].1 - 12.214).abs() < 0.01);
        assert_eq!(short_model(&r.model), "Jetson Orin NX");
        assert_eq!(gpu_name(&r.model), "NVIDIA Orin");
    }

    #[test]
    fn chip_temperature_falls_back_to_the_hottest_zone() {
        let root = fake_orin();
        fs::remove_dir_all(root.join("sys/class/thermal/thermal_zone4")).unwrap();
        let r = Jetson::detect_in(&root).unwrap().read();
        fs::remove_dir_all(&root).unwrap();
        // tj-thermal gone; the -256 °C zone is ignored.
        assert_eq!(r.chip_temp, Some(74.75));
    }

    #[test]
    fn a_desktop_is_not_a_jetson() {
        let root = fake_orin();
        fs::remove_file(root.join("etc/nv_tegra_release")).unwrap();
        fs::write(root.join("proc/device-tree/model"), "Some ARM board").unwrap();
        assert!(Jetson::detect_in(&root).is_none());
        fs::remove_dir_all(&root).unwrap();
        assert!(Jetson::detect_in(Path::new("/nonexistent")).is_none());
    }
}

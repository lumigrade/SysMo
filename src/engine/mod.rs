/* engine/mod.rs
 *
 * Runs the Mission Center engine (magpie) in a child process and samples it
 * from a background thread on request. Samples are delivered to the UI
 * through an async channel.
 *
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

use std::collections::HashMap;
use std::path::Path;
use std::sync::mpsc;
use std::thread::JoinHandle;

use glib::g_warning;

mod client;
pub mod jetson;
use client::Client;
use jetson::{Jetson, JetsonReadings};

pub use magpie_types::cpu::Cpu;
pub use magpie_types::disks::Disk;
pub use magpie_types::gpus::Gpu;
pub use magpie_types::memory::{Memory, MemoryDevice};
pub use magpie_types::network::Connection;

/// Integrated Intel graphics; hidden whenever a discrete GPU exists.
pub fn is_integrated(gpu: &Gpu) -> bool {
    gpu.vendor_id == 0x8086
}

/// NVIDIA and AMD graphics cards in this computer, from the PCI device
/// list, which needs no driver. The engine finds GPUs through their drivers,
/// and only when it starts. (Used by sysmo-reporter.)
#[allow(dead_code)]
pub fn installed_gpus() -> usize {
    count_gpus(Path::new("/sys/bus/pci/devices"))
}

fn count_gpus(pci_devices: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(pci_devices) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            let read =
                |name: &str| std::fs::read_to_string(entry.path().join(name)).unwrap_or_default();
            // Class 0x03xxxx: a display controller (VGA, 3D or other).
            read("class").trim().starts_with("0x03")
                && matches!(read("vendor").trim(), "0x10de" | "0x1002")
        })
        .count()
}

/// GPUs whose load the engine reads, integrated Intel graphics left out.
/// (Used by sysmo-reporter.)
#[allow(dead_code)]
pub fn gpus_with_load(readings: &Readings) -> usize {
    readings
        .gpus
        .values()
        .filter(|gpu| !is_integrated(gpu) && gpu.utilization_percent.is_some())
        .count()
}

/// The GPUs SysMo shows, in a stable order.
pub fn displayed_gpus(gpus: &HashMap<String, Gpu>) -> Vec<&Gpu> {
    let has_discrete = gpus.values().any(|gpu| !is_integrated(gpu));
    let mut ordered: Vec<&Gpu> = gpus
        .values()
        .filter(|gpu| !(has_discrete && is_integrated(gpu)))
        .collect();
    ordered.sort_by_key(|gpu| gpu.id.clone());
    ordered
}

/// What the Network tab shows for a computer.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct NodeLoad {
    pub cpu: f32,
    /// Average over the shown GPUs that report a load.
    pub gpu: Option<f32>,
    pub gpus: u32,
    pub cpu_temp: Option<f32>,
    /// Average over the shown GPUs that report a temperature.
    pub gpu_temp: Option<f32>,
}

pub fn node_load(readings: &Readings) -> NodeLoad {
    let gpus = displayed_gpus(&readings.gpus);
    let average = |values: Vec<f32>| {
        (!values.is_empty()).then(|| values.iter().sum::<f32>() / values.len() as f32)
    };
    NodeLoad {
        cpu: readings.cpu.total_usage_percent,
        gpu: average(
            gpus.iter()
                .filter_map(|gpu| gpu.utilization_percent)
                .collect(),
        ),
        gpus: gpus.len() as u32,
        cpu_temp: readings.cpu.temperature_celsius,
        gpu_temp: average(gpus.iter().filter_map(|gpu| gpu.temperature_c).collect()),
    }
}

/// One snapshot of everything SysMo displays.
pub struct Readings {
    pub cpu: Cpu,
    pub memory: Memory,
    /// Installed memory modules; static, so only the first sample carries them.
    pub memory_devices: Option<Vec<MemoryDevice>>,
    pub disks: Vec<Disk>,
    pub connections: HashMap<String, Connection>,
    pub gpus: HashMap<String, Gpu>,
    /// On an NVIDIA Jetson: its board power and chip temperatures.
    pub jetson: Option<JetsonReadings>,
}

/// The id of the Jetson's built-in GPU among `Readings::gpus`.
const JETSON_GPU: &str = "jetson-gpu";

/// Fill in what the engine cannot read on a Jetson: its built-in GPU (only
/// when the engine found no GPU, so nothing shows twice) and the CPU
/// temperature.
fn add_jetson(readings: &mut Readings, jetson: JetsonReadings) {
    if readings.cpu.temperature_celsius.is_none() {
        readings.cpu.temperature_celsius = jetson.cpu_temp;
    }
    if readings.gpus.is_empty() && (jetson.gpu_load.is_some() || jetson.gpu_temp.is_some()) {
        readings.gpus.insert(
            JETSON_GPU.to_owned(),
            Gpu {
                id: JETSON_GPU.to_owned(),
                device_name: Some(jetson::gpu_name(&jetson.model)),
                vendor_id: 0x10de,
                utilization_percent: jetson.gpu_load,
                temperature_c: jetson.gpu_temp,
                ..Default::default()
            },
        );
    }
    readings.jetson = Some(jetson);
}

enum Command {
    Sample,
}

pub struct Engine {
    commands: mpsc::SyncSender<Command>,
    thread: Option<JoinHandle<()>>,
}

impl Engine {
    /// Spawn the engine process and the sampling thread. Every `Readings`
    /// produced in response to `request_sample` is sent on `output`.
    pub fn start(output: async_channel::Sender<Readings>) -> Self {
        // Capacity 1 so a slow engine never builds up a backlog of requests.
        let (commands, receiver) = mpsc::sync_channel::<Command>(1);

        let thread = std::thread::Builder::new()
            .name("sysmo-engine".into())
            .spawn(move || {
                let client = Client::new();
                client.start();
                let jetson = Jetson::detect();

                // Prime the engine's rate counters; the very first request has
                // no baseline to compute speeds against.
                let _ = Self::gather(&client, None);

                let mut static_info_sent = false;
                while let Ok(Command::Sample) = receiver.recv() {
                    let mut readings = Self::gather(&client, jetson.as_ref());
                    if !static_info_sent {
                        readings.memory_devices = Some(client.memory_devices());
                        static_info_sent = true;
                    }
                    if output.send_blocking(readings).is_err() {
                        break;
                    }
                }

                client.stop();
            })
            .expect("failed to spawn the engine thread");

        Self {
            commands,
            thread: Some(thread),
        }
    }

    pub fn request_sample(&self) {
        if let Err(mpsc::TrySendError::Disconnected(_)) = self.commands.try_send(Command::Sample) {
            g_warning!("SysMo::Engine", "Sampling thread is gone");
        }
    }

    fn gather(client: &Client, jetson: Option<&Jetson>) -> Readings {
        let mut readings = Readings {
            cpu: client.cpu(),
            memory: client.memory(),
            memory_devices: None,
            disks: client.disks(),
            connections: client.connections(),
            gpus: client.gpus(),
            jetson: None,
        };
        if let Some(jetson) = jetson {
            add_jetson(&mut readings, jetson.read());
        }
        readings
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // Closing the command channel makes the thread's recv() fail, which
        // stops the engine process and ends the thread.
        let (dummy, _) = mpsc::sync_channel::<Command>(1);
        drop(std::mem::replace(&mut self.commands, dummy));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu(id: &str, vendor_id: u32, load: Option<f32>) -> Gpu {
        Gpu {
            id: id.into(),
            vendor_id,
            utilization_percent: load,
            ..Default::default()
        }
    }

    fn hot(gpu: Gpu, celsius: f32) -> Gpu {
        Gpu {
            temperature_c: Some(celsius),
            ..gpu
        }
    }

    fn readings(cpu: f32, gpus: Vec<Gpu>) -> Readings {
        Readings {
            cpu: Cpu {
                total_usage_percent: cpu,
                ..Default::default()
            },
            memory: Memory::default(),
            memory_devices: None,
            disks: Vec::new(),
            connections: HashMap::new(),
            gpus: gpus.into_iter().map(|g| (g.id.clone(), g)).collect(),
            jetson: None,
        }
    }

    fn orin() -> JetsonReadings {
        JetsonReadings {
            model: "NVIDIA Jetson Orin NX Engineering Reference Developer Kit".into(),
            gpu_load: Some(67.1),
            gpu_temp: Some(74.8),
            cpu_temp: Some(74.5),
            chip_temp: Some(74.7),
            board_watts: Some(23.7),
            rails: vec![("VDD_SOC".into(), 5.1)],
        }
    }

    #[test]
    fn a_jetson_gets_its_gpu_and_cpu_temperature() {
        let mut r = readings(20.0, Vec::new());
        add_jetson(&mut r, orin());
        let gpu = &r.gpus[JETSON_GPU];
        assert_eq!(gpu.device_name.as_deref(), Some("NVIDIA Orin"));
        assert_eq!(
            (gpu.utilization_percent, gpu.temperature_c),
            (Some(67.1), Some(74.8))
        );
        assert_eq!(r.cpu.temperature_celsius, Some(74.5));
        // So the hub's Network tab gets them too.
        let load = node_load(&r);
        assert_eq!(
            (load.gpu, load.gpu_temp, load.cpu_temp),
            (Some(67.1), Some(74.8), Some(74.5))
        );
        assert_eq!(r.jetson.as_ref().unwrap().board_watts, Some(23.7));
    }

    #[test]
    fn the_engine_readings_come_first() {
        let mut r = readings(20.0, vec![gpu("a", 0x10de, Some(10.0))]);
        r.cpu.temperature_celsius = Some(50.0);
        add_jetson(&mut r, orin());
        assert_eq!(r.gpus.len(), 1);
        assert!(r.gpus.contains_key("a"));
        assert_eq!(r.cpu.temperature_celsius, Some(50.0));
    }

    #[test]
    fn node_load_averages_the_shown_gpus() {
        let load = node_load(&readings(
            12.0,
            vec![
                gpu("a", 0x10de, Some(90.0)),
                gpu("b", 0x10de, Some(30.0)),
                // Integrated Intel graphics are left out next to a discrete GPU.
                gpu("i", 0x8086, Some(0.0)),
            ],
        ));
        assert_eq!(load.cpu, 12.0);
        assert_eq!(load.gpu, Some(60.0));
        assert_eq!(load.gpus, 2);
    }

    #[test]
    fn node_load_averages_the_shown_gpu_temperatures() {
        let mut r = readings(
            12.0,
            vec![
                hot(gpu("a", 0x10de, Some(90.0)), 70.0),
                hot(gpu("b", 0x10de, Some(30.0)), 80.0),
                // Hidden next to a discrete GPU, so not averaged in.
                hot(gpu("i", 0x8086, Some(0.0)), 40.0),
            ],
        );
        r.cpu.temperature_celsius = Some(61.0);
        let load = node_load(&r);
        assert_eq!((load.cpu_temp, load.gpu_temp), (Some(61.0), Some(75.0)));
        let cold = node_load(&readings(5.0, vec![gpu("a", 0x10de, Some(10.0))]));
        assert_eq!((cold.cpu_temp, cold.gpu_temp), (None, None));
    }

    #[test]
    fn counts_nvidia_and_amd_graphics_cards() {
        let root = std::env::temp_dir().join(format!("sysmo-pci-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (address, class, vendor) in [
            ("0000:01:00.0", "0x030000", "0x10de"), // NVIDIA VGA
            ("0000:01:00.1", "0x040300", "0x10de"), // its HDMI audio
            ("0000:02:00.0", "0x030200", "0x10de"), // NVIDIA 3D controller
            ("0000:03:00.0", "0x038000", "0x1002"), // AMD display controller
            ("0000:00:02.0", "0x030000", "0x8086"), // Intel integrated
            ("0000:04:00.0", "0x020000", "0x10ec"), // network card
        ] {
            let device = root.join(address);
            std::fs::create_dir_all(&device).unwrap();
            std::fs::write(device.join("class"), format!("{class}\n")).unwrap();
            std::fs::write(device.join("vendor"), format!("{vendor}\n")).unwrap();
        }
        assert_eq!(count_gpus(&root), 3);
        assert_eq!(count_gpus(&root.join("missing")), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn counts_gpus_with_a_load() {
        let r = readings(
            0.0,
            vec![
                gpu("a", 0x10de, Some(90.0)),
                gpu("b", 0x10de, None),
                gpu("i", 0x8086, Some(5.0)),
            ],
        );
        assert_eq!(gpus_with_load(&r), 1);
    }

    #[test]
    fn node_load_without_gpu_readings() {
        let none = node_load(&readings(5.0, Vec::new()));
        assert_eq!((none.gpu, none.gpus), (None, 0));
        // An Intel GPU on its own counts.
        let intel = node_load(&readings(5.0, vec![gpu("i", 0x8086, Some(40.0))]));
        assert_eq!((intel.gpu, intel.gpus), (Some(40.0), 1));
    }
}

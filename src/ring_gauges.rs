/* ring_gauges.rs - the four ring gauges at the top of the "This PC" page: a
 * temperature, a power draw, and disk and network speeds. Speed gauges have
 * an outer ring (read, receive) and an inner one (write, send), filled
 * against the busiest second of the last minute.
 *
 * On a Jetson: the chip's temperature, the whole board's power and the NVMe
 * drives. On a PC: the hotter of the CPU and the GPU, the GPU's power (a PC
 * has no sensor for the whole computer) and all disks.
 *
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

use std::cell::RefCell;
use std::collections::VecDeque;
use std::f64::consts::PI;
use std::rc::Rc;

use gtk::{gdk, prelude::*};

use crate::engine::{displayed_gpus, Disk, Gpu, Readings};
use crate::network_page::{HOT_ABOVE, WARM_ABOVE};
use crate::sections::{
    network_rates, rgba, set_tooltip, DISK_READ_COLOR, DISK_WRITE_COLOR, NET_IN_COLOR,
    NET_OUT_COLOR, POWER_COLORS,
};

/// The busiest second within this many seconds fills a speed ring.
const PEAK_WINDOW: usize = 60;
/// Below these speeds the rings stay near empty instead of filling up on a
/// trickle.
const NVME_FLOOR: u64 = 1 << 20;
const NETWORK_FLOOR: u64 = 64 << 10;

const COOL_COLOR: &str = "#2ec27e";
const WARM_COLOR: &str = "#f6d32d";
const HOT_COLOR: &str = "#e01b24";

/// Full scale of the GPU power ring when the card reports no power limit.
const GPU_FALLBACK_WATTS: f32 = 300.0;

const SPEED_TOOLTIP: &str = "Full is the busiest second of the last minute.";

/// One tile: its rings, the value in the middle and its name below.
struct Gauge {
    area: gtk::DrawingArea,
    rings: Rc<RefCell<Vec<(f64, gdk::RGBA)>>>,
    value: gtk::Label,
    name: gtk::Label,
    tile: gtk::Box,
}

impl Gauge {
    fn new(name: &str, tooltip: &str) -> Self {
        let rings: Rc<RefCell<Vec<(f64, gdk::RGBA)>>> = Rc::new(RefCell::new(Vec::new()));
        let area = gtk::DrawingArea::new();
        area.set_content_width(62);
        area.set_content_height(62);
        area.set_halign(gtk::Align::Center);
        area.set_draw_func({
            let rings = rings.clone();
            move |_, cr, width, height| {
                let (cx, cy) = (width as f64 / 2.0, height as f64 / 2.0);
                let rings = rings.borrow();
                // One ring is a little thicker than two side by side.
                let line = if rings.len() > 1 { 5.0 } else { 6.0 };
                cr.set_line_width(line);
                cr.set_line_cap(gtk::cairo::LineCap::Round);
                for (i, (fraction, color)) in rings.iter().enumerate() {
                    let radius = cx.min(cy) - line / 2.0 - 1.0 - i as f64 * (line + 2.0);
                    cr.set_source_rgba(1.0, 1.0, 1.0, 0.13);
                    cr.arc(cx, cy, radius, 0.0, 2.0 * PI);
                    let _ = cr.stroke();
                    if *fraction > 0.004 {
                        cr.set_source_rgba(
                            color.red() as f64,
                            color.green() as f64,
                            color.blue() as f64,
                            1.0,
                        );
                        let end = -PI / 2.0 + 2.0 * PI * fraction.clamp(0.0, 1.0);
                        cr.arc(cx, cy, radius, -PI / 2.0, end);
                        let _ = cr.stroke();
                    }
                }
            }
        });

        let value = gtk::Label::new(None);
        value.add_css_class("ring-gauge-value");
        value.set_justify(gtk::Justification::Center);
        value.set_halign(gtk::Align::Center);
        value.set_valign(gtk::Align::Center);
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&area));
        overlay.add_overlay(&value);

        let name = gtk::Label::new(Some(name));
        name.add_css_class("ring-gauge-name");

        let tile = gtk::Box::new(gtk::Orientation::Vertical, 2);
        tile.add_css_class("ring-tile");
        tile.append(&overlay);
        tile.append(&name);
        // Fixed text: a changing tooltip costs a round trip to the display
        // server every time it is set.
        set_tooltip(&tile, Some(tooltip));

        Self {
            area,
            rings,
            value,
            name,
            tile,
        }
    }

    fn set_name(&self, name: &str) {
        if self.name.label() != name {
            self.name.set_label(name);
        }
    }

    /// A temperature ring: green, yellow above 80 °C, red above 86 °C.
    fn set_temperature(&self, celsius: Option<f32>) {
        match celsius {
            Some(celsius) => {
                let rounded = celsius.round();
                let color = if rounded > HOT_ABOVE {
                    HOT_COLOR
                } else if rounded > WARM_ABOVE {
                    WARM_COLOR
                } else {
                    COOL_COLOR
                };
                self.set(
                    vec![(celsius as f64 / 100.0, color)],
                    &format!("{celsius:.1}"),
                    "°C",
                );
            }
            None => self.set(vec![(0.0, COOL_COLOR)], "–", "°C"),
        }
    }

    /// A power ring, full at `full_scale` watts.
    fn set_watts(&self, watts: Option<f32>, full_scale: f32) {
        match watts {
            Some(watts) => self.set(
                vec![((watts / full_scale) as f64, POWER_COLORS[0])],
                &format!("{watts:.1}"),
                "W",
            ),
            None => self.set(vec![(0.0, POWER_COLORS[0])], "–", "W"),
        }
    }

    /// `value` and `unit` are shown on two lines in the middle.
    fn set(&self, rings: Vec<(f64, &str)>, value: &str, unit: &str) {
        let rings: Vec<(f64, gdk::RGBA)> = rings
            .into_iter()
            .map(|(fraction, color)| (fraction, rgba(color)))
            .collect();
        if *self.rings.borrow() != rings {
            *self.rings.borrow_mut() = rings;
            self.area.queue_draw();
        }
        let markup = format!("{value}\n<small>{unit}</small>");
        if self.value.label() != markup {
            self.value.set_markup(&markup);
        }
    }
}

pub struct RingGauges {
    pub widget: gtk::Box,
    /// A Jetson board's full scale in watts; None on a PC.
    board_watts: Option<f32>,
    temperature: Gauge,
    power: Gauge,
    disk: Gauge,
    network: Gauge,
    disk_peaks: RefCell<VecDeque<u64>>,
    network_peaks: RefCell<VecDeque<u64>>,
}

impl RingGauges {
    /// A Jetson's gauges: chip temperature, board power, NVMe and network.
    pub fn jetson(axis_watts: u32) -> Self {
        Self::build(
            [
                (
                    "Chip",
                    "The hottest point inside the chip. Yellow above 80 °C, red above 86 °C.",
                ),
                (
                    "Board",
                    &format!("Power the whole module draws, out of {axis_watts} W."),
                ),
                ("NVMe", "Outer ring: reading. Inner ring: writing."),
            ],
            Some(axis_watts as f32),
        )
    }

    /// A PC's gauges: the hotter chip, the GPU's power, disks and network.
    pub fn pc() -> Self {
        Self::build(
            [
                (
                    "Temp",
                    "The hotter of the CPU and the GPU; the name below says which. \
                     Yellow above 80 °C, red above 86 °C.",
                ),
                (
                    "GPU power",
                    "Power the graphics card draws, out of its power limit. \
                     A PC has no sensor for the whole computer.",
                ),
                (
                    "Disk",
                    "All disks. Outer ring: reading. Inner ring: writing.",
                ),
            ],
            None,
        )
    }

    fn build(tiles: [(&str, &str); 3], board_watts: Option<f32>) -> Self {
        let [temperature, power, disk] = tiles;
        let temperature = Gauge::new(temperature.0, temperature.1);
        let power = Gauge::new(power.0, power.1);
        let disk = Gauge::new(disk.0, &format!("{} {SPEED_TOOLTIP}", disk.1));
        let network = Gauge::new(
            "Network",
            &format!("Outer ring: receiving. Inner ring: sending. {SPEED_TOOLTIP}"),
        );
        let widget = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        widget.set_homogeneous(true);
        widget.add_css_class("ring-gauges");
        for gauge in [&temperature, &power, &disk, &network] {
            widget.append(&gauge.tile);
        }
        Self {
            widget,
            board_watts,
            temperature,
            power,
            disk,
            network,
            disk_peaks: RefCell::new(VecDeque::new()),
            network_peaks: RefCell::new(VecDeque::new()),
        }
    }

    pub fn update(&self, readings: &Readings) {
        let (read, written) = match (&readings.jetson, self.board_watts) {
            (Some(jetson), Some(full_scale)) => {
                self.temperature.set_temperature(jetson.chip_temp);
                self.power.set_watts(jetson.board_watts, full_scale);
                nvme_rates(&readings.disks)
            }
            _ => {
                let gpus = displayed_gpus(&readings.gpus);
                match hottest(readings.cpu.temperature_celsius, &gpus) {
                    Some((celsius, chip)) => {
                        self.temperature.set_name(&format!("{chip} temp"));
                        self.temperature.set_temperature(Some(celsius));
                    }
                    None => {
                        self.temperature.set_name("Temp");
                        self.temperature.set_temperature(None);
                    }
                }
                let (watts, limit) = match gpu_power(&gpus) {
                    Some((watts, limit)) => (Some(watts), limit),
                    None => (None, None),
                };
                self.power
                    .set_watts(watts, limit.unwrap_or(GPU_FALLBACK_WATTS));
                disk_rates(&readings.disks)
            }
        };

        let (outer, inner) =
            ring_fractions(read, written, &mut self.disk_peaks.borrow_mut(), NVME_FLOOR);
        let (value, unit) = compact_rate(read.max(written));
        self.disk.set(
            vec![(outer, DISK_READ_COLOR), (inner, DISK_WRITE_COLOR)],
            &value,
            unit,
        );

        let (received, sent) = network_rates(&readings.connections);
        let (outer, inner) = ring_fractions(
            received,
            sent,
            &mut self.network_peaks.borrow_mut(),
            NETWORK_FLOOR,
        );
        let (value, unit) = compact_rate(received.max(sent));
        self.network.set(
            vec![(outer, NET_IN_COLOR), (inner, NET_OUT_COLOR)],
            &value,
            unit,
        );
    }
}

/// The hotter of the CPU and the GPUs, and which of the two it is.
fn hottest(cpu: Option<f32>, gpus: &[&Gpu]) -> Option<(f32, &'static str)> {
    let gpu = gpus
        .iter()
        .filter_map(|gpu| gpu.temperature_c)
        .reduce(f32::max);
    match (cpu, gpu) {
        (Some(cpu), Some(gpu)) if gpu > cpu => Some((gpu, "GPU")),
        (Some(cpu), _) => Some((cpu, "CPU")),
        (None, Some(gpu)) => Some((gpu, "GPU")),
        (None, None) => None,
    }
}

/// What the GPUs draw in watts, and their combined power limit when every
/// one of them reports it. None when no GPU reports its power.
fn gpu_power(gpus: &[&Gpu]) -> Option<(f32, Option<f32>)> {
    let drawing: Vec<&Gpu> = gpus
        .iter()
        .copied()
        .filter(|gpu| gpu.power_draw_watts.is_some())
        .collect();
    if drawing.is_empty() {
        return None;
    }
    let watts = drawing.iter().filter_map(|gpu| gpu.power_draw_watts).sum();
    let limit: Option<f32> = drawing.iter().map(|gpu| gpu.max_power_draw_watts).sum();
    Some((watts, limit.filter(|watts| *watts > 0.0)))
}

/// Read and write speeds of these drives together.
fn disk_rates<'a>(disks: impl IntoIterator<Item = &'a Disk>) -> (u64, u64) {
    disks.into_iter().fold((0, 0), |(read, written), disk| {
        (
            read + disk.rx_speed_bytes_ps,
            written + disk.tx_speed_bytes_ps,
        )
    })
}

/// Read and write speeds of the NVMe drives, or of all drives when there is
/// no NVMe one.
fn nvme_rates(disks: &[Disk]) -> (u64, u64) {
    let is_nvme = |disk: &&Disk| disk.id.starts_with("nvme");
    if disks.iter().any(|disk| is_nvme(&disk)) {
        disk_rates(disks.iter().filter(is_nvme))
    } else {
        disk_rates(disks)
    }
}

/// How full the outer (`a`) and inner (`b`) rings are: each against the
/// busiest second of the last minute, or `floor` if that was quieter.
fn ring_fractions(a: u64, b: u64, peaks: &mut VecDeque<u64>, floor: u64) -> (f64, f64) {
    peaks.push_back(a.max(b));
    while peaks.len() > PEAK_WINDOW {
        peaks.pop_front();
    }
    let peak = peaks.iter().copied().max().unwrap_or(0).max(floor) as f64;
    (a as f64 / peak, b as f64 / peak)
}

/// "183" and "MiB/s"; one decimal under 10.
fn compact_rate(bytes_per_second: u64) -> (String, &'static str) {
    let mut value = bytes_per_second as f64;
    let mut unit = 0;
    let units = ["B/s", "KiB/s", "MiB/s", "GiB/s"];
    while value >= 1000.0 && unit < units.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    let text = if value < 10.0 && unit > 0 {
        format!("{value:.1}")
    } else {
        format!("{value:.0}")
    };
    (text, units[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speeds_fit_in_a_ring() {
        assert_eq!(compact_rate(0), ("0".to_owned(), "B/s"));
        assert_eq!(compact_rate(512), ("512".to_owned(), "B/s"));
        assert_eq!(compact_rate(4_823_449), ("4.6".to_owned(), "MiB/s"));
        assert_eq!(compact_rate(191_889_408), ("183".to_owned(), "MiB/s"));
        assert_eq!(compact_rate(3_500_000_000), ("3.3".to_owned(), "GiB/s"));
    }

    #[test]
    fn rings_fill_against_the_last_minutes_peak() {
        let mut peaks = VecDeque::new();
        // The busiest second fills the ring...
        assert_eq!(ring_fractions(200, 50, &mut peaks, 10), (1.0, 0.25));
        // ...and stays the yardstick for the next minute.
        assert_eq!(ring_fractions(100, 0, &mut peaks, 10), (0.5, 0.0));
        for _ in 0..PEAK_WINDOW {
            ring_fractions(20, 0, &mut peaks, 10);
        }
        assert_eq!(ring_fractions(20, 10, &mut peaks, 10), (1.0, 0.5));
        // A trickle under the floor stays a sliver.
        let mut quiet = VecDeque::new();
        assert_eq!(ring_fractions(1, 0, &mut quiet, 100), (0.01, 0.0));
    }

    #[test]
    fn nvme_gauge_counts_nvme_drives() {
        let disk = |id: &str, read: u64| Disk {
            id: id.into(),
            rx_speed_bytes_ps: read,
            tx_speed_bytes_ps: read / 2,
            ..Default::default()
        };
        assert_eq!(
            nvme_rates(&[disk("nvme0n1", 100), disk("sda", 50)]),
            (100, 50)
        );
        assert_eq!(nvme_rates(&[disk("mmcblk0", 40)]), (40, 20));
        // A PC's Disk gauge counts every drive.
        assert_eq!(
            disk_rates(&[disk("nvme0n1", 100), disk("sda", 50)]),
            (150, 75)
        );
    }

    fn gpu(celsius: Option<f32>, watts: Option<f32>, limit: Option<f32>) -> Gpu {
        Gpu {
            temperature_c: celsius,
            power_draw_watts: watts,
            max_power_draw_watts: limit,
            ..Default::default()
        }
    }

    #[test]
    fn pc_temperature_is_the_hotter_chip() {
        let (cool, warm) = (gpu(Some(55.0), None, None), gpu(Some(81.0), None, None));
        assert_eq!(hottest(Some(72.0), &[&cool]), Some((72.0, "CPU")));
        assert_eq!(hottest(Some(72.0), &[&cool, &warm]), Some((81.0, "GPU")));
        assert_eq!(hottest(None, &[&cool]), Some((55.0, "GPU")));
        assert_eq!(hottest(Some(40.0), &[]), Some((40.0, "CPU")));
        assert_eq!(hottest(None, &[&gpu(None, None, None)]), None);
    }

    #[test]
    fn pc_power_is_the_gpus_against_their_limit() {
        let rtx = gpu(None, Some(180.0), Some(320.0));
        assert_eq!(gpu_power(&[&rtx]), Some((180.0, Some(320.0))));
        // Two cards: both draws, both limits.
        let second = gpu(None, Some(20.0), Some(170.0));
        assert_eq!(gpu_power(&[&rtx, &second]), Some((200.0, Some(490.0))));
        // A limit missing on one card: no limit, so the fallback scale.
        let unknown = gpu(None, Some(20.0), None);
        assert_eq!(gpu_power(&[&rtx, &unknown]), Some((200.0, None)));
        // Cards that report no power are left out; none at all is None.
        let silent = gpu(Some(50.0), None, None);
        assert_eq!(gpu_power(&[&rtx, &silent]), Some((180.0, Some(320.0))));
        assert_eq!(gpu_power(&[&silent]), None);
    }
}

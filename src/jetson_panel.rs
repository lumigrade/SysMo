/* jetson_panel.rs - the four ring gauges at the top of SysMo on a Jetson:
 * the chip's temperature, the whole board's power, and NVMe and network
 * speeds. Speed gauges have an outer ring (read, receive) and an inner one
 * (write, send), filled against the busiest second of the last minute.
 *
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::f64::consts::PI;
use std::rc::Rc;

use gtk::{gdk, prelude::*};

use crate::engine::jetson::JetsonReadings;
use crate::engine::{Connection, Disk};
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

/// One tile: its rings, the value in the middle and its name below.
struct Gauge {
    area: gtk::DrawingArea,
    rings: Rc<RefCell<Vec<(f64, gdk::RGBA)>>>,
    value: gtk::Label,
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
        value.add_css_class("jetson-gauge-value");
        value.set_justify(gtk::Justification::Center);
        value.set_halign(gtk::Align::Center);
        value.set_valign(gtk::Align::Center);
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&area));
        overlay.add_overlay(&value);

        let label = gtk::Label::new(Some(name));
        label.add_css_class("jetson-gauge-name");

        let tile = gtk::Box::new(gtk::Orientation::Vertical, 2);
        tile.add_css_class("jetson-tile");
        tile.append(&overlay);
        tile.append(&label);
        // Fixed text: a changing tooltip costs a round trip to the display
        // server every time it is set.
        set_tooltip(&tile, Some(tooltip));

        Self {
            area,
            rings,
            value,
            tile,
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

pub struct JetsonGauges {
    pub widget: gtk::Box,
    axis_watts: f64,
    chip: Gauge,
    board: Gauge,
    nvme: Gauge,
    network: Gauge,
    nvme_peaks: RefCell<VecDeque<u64>>,
    network_peaks: RefCell<VecDeque<u64>>,
}

impl JetsonGauges {
    pub fn new(axis_watts: u32) -> Self {
        let chip = Gauge::new(
            "Chip",
            "The hottest point inside the chip. Yellow above 80 °C, red above 86 °C.",
        );
        let board = Gauge::new(
            "Board",
            &format!("Power the whole module draws, out of {axis_watts} W."),
        );
        let nvme = Gauge::new(
            "NVMe",
            "Outer ring: reading. Inner ring: writing. \
             Full is the busiest second of the last minute.",
        );
        let network = Gauge::new(
            "Network",
            "Outer ring: receiving. Inner ring: sending. \
             Full is the busiest second of the last minute.",
        );
        let widget = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        widget.set_homogeneous(true);
        widget.add_css_class("jetson-gauges");
        for gauge in [&chip, &board, &nvme, &network] {
            widget.append(&gauge.tile);
        }
        Self {
            widget,
            axis_watts: axis_watts as f64,
            chip,
            board,
            nvme,
            network,
            nvme_peaks: RefCell::new(VecDeque::new()),
            network_peaks: RefCell::new(VecDeque::new()),
        }
    }

    pub fn update(
        &self,
        jetson: &JetsonReadings,
        disks: &[Disk],
        connections: &HashMap<String, Connection>,
    ) {
        match jetson.chip_temp {
            Some(celsius) => {
                let rounded = celsius.round();
                let color = if rounded > HOT_ABOVE {
                    HOT_COLOR
                } else if rounded > WARM_ABOVE {
                    WARM_COLOR
                } else {
                    COOL_COLOR
                };
                self.chip.set(
                    vec![(celsius as f64 / 100.0, color)],
                    &format!("{celsius:.1}"),
                    "°C",
                );
            }
            None => self.chip.set(vec![(0.0, COOL_COLOR)], "–", "°C"),
        }

        match jetson.board_watts {
            Some(watts) => self.board.set(
                vec![(watts as f64 / self.axis_watts, POWER_COLORS[0])],
                &format!("{watts:.1}"),
                "W",
            ),
            None => self.board.set(vec![(0.0, POWER_COLORS[0])], "–", "W"),
        }

        let (read, written) = nvme_rates(disks);
        let (outer, inner) =
            ring_fractions(read, written, &mut self.nvme_peaks.borrow_mut(), NVME_FLOOR);
        let (value, unit) = compact_rate(read.max(written));
        self.nvme.set(
            vec![(outer, DISK_READ_COLOR), (inner, DISK_WRITE_COLOR)],
            &value,
            unit,
        );

        let (received, sent) = network_rates(connections);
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

/// Read and write speeds of the NVMe drives, or of all drives when there is
/// no NVMe one.
fn nvme_rates(disks: &[Disk]) -> (u64, u64) {
    let nvme: Vec<&Disk> = disks
        .iter()
        .filter(|disk| disk.id.starts_with("nvme"))
        .collect();
    let chosen: Vec<&Disk> = if nvme.is_empty() {
        disks.iter().collect()
    } else {
        nvme
    };
    chosen.iter().fold((0, 0), |(read, written), disk| {
        (
            read + disk.rx_speed_bytes_ps,
            written + disk.tx_speed_bytes_ps,
        )
    })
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
    }
}

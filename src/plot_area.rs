use crate::{
    device::DeviceManager,
    device_worker::ContinuousBatch,
    worker_interface::{CaptureModeFlat, FleaScopeDevice},
};
use egui::{Color32, RichText};
use egui_plot::{Line, Plot, PlotPoints};
use std::collections::VecDeque;
use std::time::Instant;

#[derive(Clone)]
pub struct ContinuousBuffer {
    samples: VecDeque<f64>,
    /// Runs of consecutive samples in `samples`, oldest first. Batches lost while the
    /// UI was not draining, or a restart of the stream, separate one run from the next.
    runs: VecDeque<Run>,
    sample_rate_hz: u32,
    /// Samples received since creation; the global index of the next sample.
    total_samples: u64,
}

#[derive(Clone, Copy)]
struct Run {
    /// Global index of the run's first sample.
    first_index: u64,
    len: usize,
}

/// Running mean of the samples falling into one plot bin.
struct Bin {
    id: i64,
    t_min: f64,
    sum: f64,
    count: u32,
}

impl Bin {
    fn mean(&self) -> f64 {
        self.sum / f64::from(self.count)
    }
}

impl ContinuousBuffer {
    pub fn new(sample_rate_hz: u32) -> Self {
        Self {
            samples: VecDeque::new(),
            runs: VecDeque::new(),
            sample_rate_hz,
            total_samples: 0,
        }
    }

    /// With `starts_stream`, `batch` begins a new run even right after the last one.
    pub fn add_batch(&mut self, batch: &[f64], starts_stream: bool) {
        profiling::scope!("ContinuousBuffer::add_batch");

        match self.runs.back_mut() {
            Some(run)
                if !starts_stream && run.first_index + run.len as u64 == self.total_samples =>
            {
                run.len += batch.len();
            }
            _ => self.runs.push_back(Run {
                first_index: self.total_samples,
                len: batch.len(),
            }),
        }
        self.total_samples += batch.len() as u64;
        self.samples.extend(batch);
    }

    /// Appends every batch the worker has sent since the last frame. Batches the
    /// channel overwrote while the UI was not draining leave a gap in the time axis,
    /// so the samples before it are not joined to the ones after it. Neither is the
    /// first batch of a restarted stream joined to the samples of the stream before it.
    pub fn drain_batches(&mut self, rx: &mut tokio::sync::broadcast::Receiver<ContinuousBatch>) {
        use tokio::sync::broadcast::error::TryRecvError;

        let mut lost_batches = 0;
        loop {
            match rx.try_recv() {
                Ok(batch) => {
                    profiling::scope!("add_single_batch");
                    tracing::debug!("Received batch with {} points", batch.samples.len());
                    if lost_batches > 0 {
                        // The worker reads fixed-size batches, so the lost ones were this long too.
                        self.total_samples += lost_batches * batch.samples.len() as u64;
                        lost_batches = 0;
                    }
                    self.add_batch(&batch.samples, batch.starts_stream);
                }
                Err(TryRecvError::Lagged(n)) => {
                    tracing::debug!("UI fell behind: {n} continuous batches were overwritten");
                    lost_batches += n;
                }
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
    }

    fn cleanup_old_batches(&mut self, keep_time: f64) {
        profiling::scope!("ContinuousBuffer::cleanup_old_batches");

        let keep_samples = (keep_time * self.sample_rate_hz as f64) as u64;
        let cutoff = self.total_samples.saturating_sub(keep_samples);
        while let Some(run) = self.runs.front_mut() {
            let excess = (cutoff.saturating_sub(run.first_index) as usize).min(run.len);
            self.samples.drain(..excess);
            if excess < run.len {
                run.first_index += excess as u64;
                run.len -= excess;
                break;
            }
            self.runs.pop_front();
        }
    }

    /// Mean-decimates the last `window_duration` seconds to about one point per pixel,
    /// as one (times, values) segment per run, so no line spans lost batches. With
    /// `wrap`, a run crossing the wrap point is split there into two segments.
    /// Bins are aligned to absolute time so they stay put while the signal scrolls.
    pub fn get_data_in_window(
        &self,
        window_duration: f64,
        wrap: bool,
        plot_width: u32,
    ) -> Vec<(Vec<f64>, Vec<f64>)> {
        profiling::scope!("ContinuousBuffer::get_data_in_window");

        let rate = f64::from(self.sample_rate_hz);
        let window_start = self
            .total_samples
            .saturating_sub((window_duration * rate).round() as u64);
        let mut segments = Vec::new();
        let mut run_start = 0;
        for run in &self.runs {
            let skip = (window_start.saturating_sub(run.first_index) as usize).min(run.len);
            let samples = self.samples.range(run_start + skip..run_start + run.len);
            run_start += run.len;
            let mut points = Self::decimate(
                samples,
                run.first_index + skip as u64,
                rate,
                window_duration,
                plot_width,
            );
            if wrap {
                for (t, _) in &mut points {
                    *t %= window_duration;
                }
                // Wrapped times fall back to the start where the run crosses the wrap point.
                segments.extend(
                    points
                        .chunk_by(|a, b| a.0 < b.0)
                        .map(|lap| lap.iter().copied().unzip()),
                );
            } else if !points.is_empty() {
                segments.push(points.into_iter().unzip());
            }
        }
        segments
    }

    /// Bins consecutive samples starting at global index `first_index`.
    fn decimate<'a>(
        samples: impl Iterator<Item = &'a f64>,
        first_index: u64,
        rate: f64,
        window_duration: f64,
        plot_width: u32,
    ) -> Vec<(f64, f64)> {
        // Bin ids come from integer sample indices so float error never moves a
        // sample across a bin edge.
        let samples_per_bin = window_duration * rate / f64::from(plot_width);

        let mut bins: Vec<Bin> = Vec::with_capacity(plot_width as usize + 2);
        for (i, &v) in samples.enumerate() {
            let index = first_index + i as u64;
            let id = (index as f64 / samples_per_bin).floor() as i64;
            match bins.last_mut() {
                Some(bin) if bin.id == id => {
                    bin.sum += v;
                    bin.count += 1;
                }
                _ => bins.push(Bin {
                    id,
                    t_min: index as f64 / rate,
                    sum: v,
                    count: 1,
                }),
            }
        }

        // The first and last bins are only partially filled.
        let full_bins = bins
            .get(1..bins.len().saturating_sub(1))
            .unwrap_or_default();
        full_bins.iter().map(|b| (b.t_min, b.mean())).collect()
    }
}

/// Bitmask summary of consecutive digital samples.
#[derive(Clone, Copy)]
struct DigitalBin {
    t: f64,
    /// Channels high in every sample of the bin.
    all_high: u16,
    /// Channels high in at least one sample; differs from `all_high` where a channel toggled.
    any_high: u16,
    /// Channels in the stream's mask for every sample of the bin; others were not measured.
    sampled: u16,
    count: usize,
}

/// Rolling buffer for digital-stream samples, decimated into bins that keep every
/// edge: a channel that toggled inside a bin is drawn as a vertical line.
/// Sample rate is estimated using a 0.5 s windowed counter so that draining
/// multiple batches in the same render frame does not produce a near-zero
/// elapsed time and a false Msps reading.
pub struct DigitalStreamBuffer {
    bins: VecDeque<DigitalBin>,
    /// Bin still collecting samples; carries over between packets.
    pending: Option<DigitalBin>,
    last_t: f64,
    /// Samples streamed but not yet on the time axis: dropped on the way, or received
    /// while a free-run rate was unknown. Left as a gap once the rate is known.
    unplaced_samples: usize,
    /// Estimated samples / second (from windowed counter); 0 until measured.
    pub sample_rate_hz: f64,
    /// Exact rate from the FW config; `None` for free-run (`us_per_sample` == 0).
    configured_rate_hz: Option<f64>,
    /// Display window in seconds; kept in sync from the plot arm each frame.
    window_s: f64,
    /// Accumulated sample count since the rate window opened.
    rate_samples: u64,
    /// When the current rate-measurement window opened.
    rate_window_start: Option<Instant>,
    last_batch: Option<Instant>,
}

impl DigitalStreamBuffer {
    const RATE_WINDOW_SECS: f64 = 0.5;
    /// Target display density: `MAX_POINTS` bins per `window_s`.
    const MAX_POINTS: usize = 2048;
    /// Memory safety cap: 65 536 bins × 32 bytes ≈ 2 MB.
    const MEMORY_CAP: usize = 65_536;

    pub fn new() -> Self {
        Self {
            bins: VecDeque::new(),
            pending: None,
            last_t: 0.0,
            unplaced_samples: 0,
            sample_rate_hz: 0.0,
            configured_rate_hz: None,
            window_s: 1.0,
            rate_samples: 0,
            rate_window_start: None,
            last_batch: None,
        }
    }

    fn set_configured_us_per_sample(&mut self, us: u32) {
        let configured = (us > 0).then(|| 1_000_000.0 / f64::from(us));
        if configured != self.configured_rate_hz {
            // The stream restarts at the new rate; the old estimate no longer applies,
            // and the old stream's unplaced samples cannot be spaced at the new rate.
            self.reset_rate();
            self.unplaced_samples = 0;
        }
        self.configured_rate_hz = configured;
    }

    pub fn set_window_s(&mut self, window_s: f64) {
        self.window_s = window_s.max(0.001);
    }

    /// Forget the rate estimate once batches stop arriving (paused, stopped or
    /// failed stream), so it neither shows a stale value nor spans the gap.
    pub fn expire_idle_rate(&mut self) {
        if self
            .last_batch
            .is_some_and(|t| t.elapsed().as_secs_f64() >= Self::RATE_WINDOW_SECS)
        {
            self.reset_rate();
        }
    }

    fn reset_rate(&mut self) {
        self.sample_rate_hz = 0.0;
        self.rate_samples = 0;
        self.rate_window_start = None;
        self.last_batch = None;
    }

    /// Append samples decoded with `channel_mask`; bits outside it are 0, not measured lows.
    /// `us_per_sample` is the interval the batch was streamed at, so batches queued
    /// before a rate change keep their own spacing. `lost_samples` were streamed just
    /// before this batch but dropped on the way.
    pub fn add_batch(
        &mut self,
        channel_mask: u16,
        us_per_sample: u32,
        lost_samples: usize,
        batch: &[u16],
    ) {
        if batch.is_empty() {
            return;
        }
        self.set_configured_us_per_sample(us_per_sample);
        self.unplaced_samples += lost_samples;
        self.expire_idle_rate();
        self.last_batch = Some(Instant::now());
        self.rate_samples += batch.len() as u64;
        let window_start = self.rate_window_start.get_or_insert_with(Instant::now);
        let elapsed = window_start.elapsed().as_secs_f64();
        if elapsed >= Self::RATE_WINDOW_SECS {
            self.sample_rate_hz = self.rate_samples as f64 / elapsed;
            self.rate_samples = 0;
            self.rate_window_start = Some(Instant::now());
        }

        // Free-run samples can't be placed on the time axis until the rate is measured.
        let rate = match self.configured_rate_hz {
            Some(rate) => rate,
            None if self.sample_rate_hz > 0.0 => self.sample_rate_hz,
            None => {
                self.unplaced_samples += batch.len();
                return;
            }
        };
        let dt = 1.0 / rate;
        let step = ((rate * self.window_s / Self::MAX_POINTS as f64) as usize).max(1);

        if self.unplaced_samples > 0 {
            // Nothing is drawn for the unplaced samples: end the bin before them and
            // mark their time unsampled, so no line spans the gap.
            if let Some(bin) = self.pending.take() {
                self.bins.push_back(bin);
            }
            self.bins.push_back(DigitalBin {
                t: self.last_t,
                all_high: 0,
                any_high: 0,
                sampled: 0,
                count: 0,
            });
            self.last_t += std::mem::take(&mut self.unplaced_samples) as f64 * dt;
        }

        for &sample in batch {
            let bin = self.pending.get_or_insert(DigitalBin {
                t: self.last_t,
                all_high: u16::MAX,
                any_high: 0,
                sampled: u16::MAX,
                count: 0,
            });
            bin.all_high &= sample;
            bin.any_high |= sample;
            bin.sampled &= channel_mask;
            bin.count += 1;
            if bin.count >= step {
                self.bins.push_back(*bin);
                self.pending = None;
            }
            self.last_t += dt;
        }
    }

    pub fn cleanup(&mut self, keep_seconds: f64) {
        let cutoff = self.last_t - keep_seconds;
        while self.bins.front().is_some_and(|bin| bin.t < cutoff) {
            self.bins.pop_front();
        }
        let excess = self.bins.len().saturating_sub(Self::MEMORY_CAP);
        self.bins.drain(..excess);
    }

    /// Return (`x_times`, `y_values`) segments for `channel` (0-8) over the last `window_s`
    /// seconds, one per run of bins that sampled the channel, so nothing is drawn where it
    /// was not in the stream's mask.
    /// At most 2 × `MAX_POINTS` entries: a bin where the channel toggled yields both levels.
    pub fn get_channel_segments(&self, channel: usize, window_s: f64) -> Vec<(Vec<f64>, Vec<f64>)> {
        let cutoff = self.last_t - window_s;
        let level = |mask: u16| f64::from((mask >> channel) & 1);
        let toggled = |bin: &DigitalBin| ((bin.all_high ^ bin.any_high) >> channel) & 1 == 1;
        let mut segments = Vec::new();
        let mut x = Vec::new();
        let mut y = Vec::new();
        let mut bins = self.bins.iter().filter(|bin| bin.t >= cutoff).peekable();
        while let Some(bin) = bins.next() {
            if (bin.sampled >> channel) & 1 == 0 {
                if !x.is_empty() {
                    segments.push((std::mem::take(&mut x), std::mem::take(&mut y)));
                }
                continue;
            }
            let t = bin.t - cutoff;
            let low = level(bin.all_high);
            if toggled(bin) {
                // Draw the edge starting from the level the line is already at; at a
                // segment start, from the opposite of the level the next bin settles at.
                let from = y.last().copied().unwrap_or_else(|| match bins.peek() {
                    Some(next) if (next.sampled >> channel) & 1 == 1 && !toggled(next) => {
                        1.0 - level(next.all_high)
                    }
                    _ => low,
                });
                x.extend([t, t]);
                y.extend([from, 1.0 - from]);
            } else {
                x.push(t);
                y.push(low);
            }
        }
        if !x.is_empty() {
            segments.push((x, y));
        }
        segments
    }
}

pub struct PlotArea {
    plot_height: f32,
    colors: Vec<Color32>,
    show_grid: bool,
    continuous_buffers: std::collections::HashMap<String, ContinuousBuffer>,
    width: u32,
}

/// One unbroken run of samples as (times, values).
type Segment = (Vec<f64>, Vec<f64>);

impl Default for PlotArea {
    fn default() -> Self {
        Self {
            plot_height: 200.0,
            colors: vec![
                Color32::YELLOW,
                Color32::LIGHT_BLUE,
                Color32::LIGHT_GREEN,
                Color32::LIGHT_RED,
                Color32::from_rgb(255, 165, 0),   // Orange
                Color32::from_rgb(128, 0, 128),   // Purple
                Color32::from_rgb(255, 192, 203), // Pink
                Color32::from_rgb(0, 255, 255),   // Cyan
                Color32::from_rgb(255, 20, 147),  // Deep Pink
                Color32::from_rgb(50, 205, 50),   // Lime Green
            ],
            show_grid: true,
            continuous_buffers: std::collections::HashMap::new(),
            width: 1500,
        }
    }
}

impl PlotArea {
    pub fn ui(&mut self, ui: &mut egui::Ui, device_manager: &mut DeviceManager) {
        profiling::scope!("PlotArea::ui");

        ui.heading("📈 Oscilloscope Display");

        ui.horizontal(|ui| {
            ui.checkbox(&mut self.show_grid, "Show Grid");
            ui.separator();
            ui.label("Plot Height:");
            ui.add(egui::Slider::new(&mut self.plot_height, 100.0..=400.0).suffix("px"));
        });

        ui.separator();

        self.drop_stale_stream_buffers(device_manager.get_devices_mut());

        // Use a more efficient scroll area that takes available space
        let available_height = ui.available_height();

        egui::ScrollArea::vertical()
            .auto_shrink([false, false]) // Don't shrink, use full available space
            .max_height(available_height)
            .show(ui, |ui| {
                // Set minimum width to prevent horizontal clipping
                ui.set_min_width(ui.available_width());

                for (device_idx, device) in device_manager.get_devices_mut().iter_mut().enumerate()
                {
                    let connected = device.status().connected;
                    ui.group(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&device.name).heading().strong());
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(format!("📡 {}", device.name));
                                    if connected {
                                        ui.colored_label(Color32::GREEN, "●");
                                    } else {
                                        ui.colored_label(Color32::RED, "●");
                                        ui.colored_label(
                                            Color32::RED,
                                            "Disconnected: showing last data",
                                        );
                                    }
                                },
                            );
                        });

                        // Analog Channel Plot (not available in Digital Stream mode)
                        if device.is_analog_enabled()
                            && device.get_capture_mode() != CaptureModeFlat::DigitalStream
                        {
                            ui.label(RichText::new("Analog Channel (12-bit)").strong());
                            self.render_analog_plot(ui, device, device_idx);
                        }

                        // Digital Channels Plot
                        if device.any_digital_enabled()
                            || device.get_capture_mode() == CaptureModeFlat::DigitalStream
                        {
                            let label =
                                if device.get_capture_mode() == CaptureModeFlat::DigitalStream {
                                    "Digital Stream"
                                } else {
                                    "Digital Channels"
                                };
                            ui.label(RichText::new(label).strong());
                            self.render_digital_plot(ui, device, device_idx);
                        }
                    });

                    ui.add_space(10.0);
                }

                if device_manager.get_devices().is_empty() {
                    ui.vertical_centered(|ui| {
                        ui.add_space(50.0);
                        ui.label(RichText::new("No devices connected").size(16.0).weak());
                        ui.label("Add a device from the control panel →");
                    });
                }
            });
    }

    /// Drops the stream buffers of devices that are gone or no longer in that stream's
    /// mode, and the batches still queued for the latter, so the next stream starts on an
    /// empty plot instead of joining the old samples.
    fn drop_stale_stream_buffers(&mut self, devices: &mut [FleaScopeDevice]) {
        for device in devices.iter_mut() {
            if device.get_capture_mode() != CaptureModeFlat::Continuous
                && !device.batch_rx.is_empty()
            {
                device.batch_rx = device.batch_rx.resubscribe();
            }
            if device.get_capture_mode() != CaptureModeFlat::DigitalStream {
                device.digital_stream_buffer = DigitalStreamBuffer::new();
                while device.digital_batch_rx.try_recv().is_ok() {}
            }
        }
        self.continuous_buffers.retain(|name, _| {
            devices.iter().any(|device| {
                device.name == *name && device.get_capture_mode() == CaptureModeFlat::Continuous
            })
        });
    }

    /// One (times, values) segment per unbroken run of samples.
    fn get_analog_data(&mut self, device: &mut FleaScopeDevice) -> Vec<(Vec<f64>, Vec<f64>)> {
        profiling::scope!("get_plot_data");

        match &device.get_capture_mode() {
            CaptureModeFlat::Continuous => {
                // Process any new batches from the channel
                {
                    profiling::scope!("process_channel_batches");
                    let device_name = &device.name;
                    let buffer = self
                        .continuous_buffers
                        .entry(device_name.clone())
                        .or_insert_with(|| {
                            profiling::scope!("create_new_buffer");
                            ContinuousBuffer::new(51_436)
                        }); // 1 second max buffer

                    buffer.drain_batches(&mut device.batch_rx);
                    tracing::debug!("Cleaning up old batches");
                    buffer.cleanup_old_batches(device.get_continuous_config().buffer_time);
                }
                profiling::scope!("continuous_mode_data");

                let device_name = &device.name;

                // Get windowed data from our channel-fed buffer
                if let Some(buffer) = self.continuous_buffers.get(device_name) {
                    profiling::scope!("buffer_windowed_data");
                    buffer.get_data_in_window(
                        device.get_continuous_config().buffer_time,
                        device.wrap,
                        self.width,
                    )
                } else {
                    Vec::new()
                }
            }
            CaptureModeFlat::Triggered => {
                let data = device.data.load();
                profiling::scope!("triggered_mode_data");
                vec![data.get_analog_data()]
            }
            CaptureModeFlat::DigitalStream => {
                // No analog channel in digital stream mode
                Vec::new()
            }
        }
    }

    fn render_analog_plot(
        &mut self,
        ui: &mut egui::Ui,
        device: &mut FleaScopeDevice,
        device_idx: usize,
    ) {
        profiling::scope!("PlotArea::render_analog_plot");

        let segments = self.get_analog_data(device);

        if segments.iter().all(|(x_data, _)| x_data.is_empty()) {
            ui.label("No data available");
            return;
        }

        let plot = Plot::new(format!("analog_plot_{device_idx}"))
            .height(self.plot_height)
            .show_grid(self.show_grid)
            .auto_bounds([true, true])
            .allow_zoom(true)
            .allow_drag(true)
            .allow_scroll(false);

        let plot_response = plot.show(ui, |plot_ui| {
            // One line per segment, so nothing is drawn across lost samples.
            for (x_data, y_data) in segments {
                let filtered_data: Vec<[f64; 2]> = x_data
                    .iter()
                    .zip(y_data.iter())
                    .map(|(x, y)| [*x, *y])
                    .collect();

                if !filtered_data.is_empty() {
                    let filtered_points = PlotPoints::from(filtered_data);
                    let line = Line::new("Analog", filtered_points)
                        .color(self.colors[0])
                        .width(2.0);
                    plot_ui.line(line);
                }
            }
        });
        self.width = plot_response.response.rect.width() as u32;
    }

    fn render_digital_plot(
        &mut self,
        ui: &mut egui::Ui,
        device: &mut FleaScopeDevice,
        device_idx: usize,
    ) {
        match device.get_capture_mode() {
            CaptureModeFlat::Continuous => {
                ui.label("Digital plotting not supported in Continuous mode");
            }
            CaptureModeFlat::Triggered => {
                let data = device.data.load();
                let x_data = &data.x_values;

                if x_data.is_empty() {
                    ui.label("No data available");
                    return;
                }

                let plot = Plot::new(format!("digital_plot_{device_idx}"))
                    .height(self.plot_height * 1.5)
                    .show_grid(self.show_grid)
                    .auto_bounds([true, true])
                    .allow_zoom(true)
                    .allow_drag(true)
                    .allow_scroll(false)
                    .y_axis_min_width(40.0);

                plot.show(ui, |plot_ui| {
                    for ch in 0..9 {
                        if !device.is_digital_enabled(ch) {
                            continue;
                        }
                        let (x_data, y_data) = data.get_digital_channel_data(ch);
                        let filtered_data: Vec<[f64; 2]> = x_data
                            .iter()
                            .zip(y_data.iter())
                            .map(|(x, y)| [*x, *y + ch as f64 * 1.2])
                            .collect();
                        if !filtered_data.is_empty() {
                            let filtered_points = PlotPoints::from(filtered_data);
                            let color_idx = (ch + 1) % self.colors.len();
                            let line = Line::new(format!("D{ch}"), filtered_points)
                                .color(self.colors[color_idx])
                                .width(1.5);
                            plot_ui.line(line);
                        }
                    }
                });
            }
            CaptureModeFlat::DigitalStream => {
                let Some(channel_data) = Self::get_digital_stream_data(device) else {
                    ui.label("No active channels");
                    return;
                };

                let plot = Plot::new(format!("digital_stream_plot_{device_idx}"))
                    .height(self.plot_height * 1.5)
                    .show_grid(self.show_grid)
                    .auto_bounds([true, true])
                    .allow_zoom(true)
                    .allow_drag(true)
                    .allow_scroll(false)
                    .y_axis_min_width(40.0);

                let colors = self.colors.clone();
                plot.show(ui, |plot_ui| {
                    for (ch, segments) in channel_data.into_iter().enumerate() {
                        // One line per sampled run, so gaps where the channel was not
                        // in the mask stay empty.
                        for (x_data, y_data) in segments {
                            let filtered_data: Vec<[f64; 2]> = x_data
                                .iter()
                                .zip(y_data.iter())
                                .map(|(x, y)| [*x, *y + ch as f64 * 1.2])
                                .collect();
                            if !filtered_data.is_empty() {
                                let filtered_points = PlotPoints::from(filtered_data);
                                let color_idx = (ch + 1) % colors.len();
                                let line = Line::new(format!("D{ch}"), filtered_points)
                                    .color(colors[color_idx])
                                    .width(1.5);
                                plot_ui.line(line);
                            }
                        }
                    }
                });
            }
        }
    }

    /// Feeds this frame's digital-stream batches into the device's buffer and returns,
    /// per channel D0-D8, one (times, levels) segment per sampled run; a channel that is
    /// not in the stream mask or not enabled gets none. `None` when no channel is both.
    fn get_digital_stream_data(device: &mut FleaScopeDevice) -> Option<Vec<Vec<Segment>>> {
        let window_s = device.get_digital_stream_buffer_window_s();
        let mask = device.get_digital_stream_channel_mask();
        let shown: [bool; 9] =
            std::array::from_fn(|ch| (mask >> ch) & 1 != 0 && device.is_digital_enabled(ch));
        let buffer = &mut device.digital_stream_buffer;
        // Sync window before draining so step is correct for this frame's batches.
        buffer.set_window_s(window_s);

        while let Ok((channel_mask, us, lost, batch)) = device.digital_batch_rx.try_recv() {
            buffer.add_batch(channel_mask, us, lost, &batch);
        }
        buffer.cleanup(window_s * 2.0);
        buffer.expire_idle_rate();

        if !shown.contains(&true) {
            return None;
        }

        Some(
            (0..9)
                .map(|ch| {
                    if !shown[ch] {
                        return Vec::new();
                    }
                    buffer.get_channel_segments(ch, window_s)
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::device::{CaptureMode, WaveformConfig};
    use crate::device_worker::send_continuous_batch;
    use std::sync::Arc;

    /// After ~33 min of streaming at 1 MHz, absolute bin ids exceed `i32::MAX`
    /// for the smallest window; binning must still produce the window.
    #[test]
    fn bins_window_after_long_capture() {
        let mut buf = ContinuousBuffer::new(1_000_000);
        buf.total_samples = 2_000_000_000;
        buf.add_batch(&[1.0; 1000], false);

        let mut segments = buf.get_data_in_window(0.001, false, 1500);
        assert_eq!(segments.len(), 1);
        let (times, values) = segments.remove(0);

        // Bins are narrower than a sample: one point per sample minus both edge bins.
        assert_eq!(times.len(), 998);
        assert_eq!(values.len(), 998);
        assert!(times.iter().all(|&t| t >= 2000.0));
        assert!(values.iter().all(|&v| (v - 1.0).abs() < f64::EPSILON));
    }

    /// While the UI is not draining (window minimized, frames skipped) the worker
    /// streams on. The next frame must show the newest batches, keep the history it
    /// already drew, and not join the two as if nothing was lost in between.
    #[test]
    fn stalled_ui_shows_newest_batches_after_a_gap_in_its_history() {
        let (tx, mut rx) = tokio::sync::broadcast::channel(4);
        let mut buf = ContinuousBuffer::new(1000);
        for _ in 0..5 {
            send_continuous_batch(&tx, Arc::new([0.0; 10]), false);
            buf.drain_batches(&mut rx);
        }
        for i in 1..=6 {
            send_continuous_batch(&tx, Arc::new([f64::from(i); 10]), false);
        }
        // Six batches arrive during the stall; the channel holds four.
        buf.drain_batches(&mut rx);
        buf.cleanup_old_batches(1.0);

        // One point per sample, both edge bins of each segment dropped.
        let segments = buf.get_data_in_window(1.0, false, 1000);
        assert_eq!(segments.len(), 2);
        let (history_times, history) = &segments[0];
        assert_eq!(history, &[0.0; 48]);
        assert!((history_times[0] - 0.001).abs() < 1e-9);
        let (times, values) = &segments[1];
        let newest: Vec<f64> = (3..=6).flat_map(|i| [f64::from(i); 10]).collect();
        assert_eq!(values, &newest[1..newest.len() - 1]);
        // Batch 3 starts at sample 70: after the 50 drawn samples and the lost batches 1 and 2.
        assert!((times[0] - 0.071).abs() < 1e-9, "first point at {times:?}");
    }

    /// In wrap mode a run that crosses the wrap point is drawn as two lines, so no
    /// line connects its newest point back to its oldest across the lost samples.
    #[test]
    fn wrapped_run_is_split_at_the_wrap_point() {
        // 1 kHz, 1 s window ending at sample 1300: received 300..1100 and 1200..1300.
        let mut buf = ContinuousBuffer::new(1000);
        buf.add_batch(&[0.0; 1100], false);
        buf.total_samples += 100;
        buf.add_batch(&[1.0; 100], false);

        let segments = buf.get_data_in_window(1.0, true, 1000);
        let spans: Vec<(f64, f64)> = segments
            .iter()
            .map(|(times, _)| {
                assert!(times.is_sorted_by(|a, b| a < b), "unordered: {times:?}");
                (times[0], times[times.len() - 1])
            })
            .collect();
        for (i, a) in spans.iter().enumerate() {
            // Nothing is drawn over the lost samples at 0.1..0.2 s.
            assert!(a.1 < 0.1 || a.0 > 0.2, "segment {a:?} spans the gap");
            for b in &spans[i + 1..] {
                assert!(a.1 < b.0 || b.1 < a.0, "segments {a:?} and {b:?} overlap");
            }
        }
    }

    /// Lost batches older than the window take the history before them out with them.
    #[test]
    fn cleanup_drops_runs_that_left_the_window() {
        let mut buf = ContinuousBuffer::new(1000);
        buf.add_batch(&[0.0; 10], false);
        buf.total_samples += 500;
        buf.add_batch(&[1.0; 600], false);
        buf.cleanup_old_batches(0.5);

        let segments = buf.get_data_in_window(0.5, false, 500);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].1, [1.0; 498]);
        assert_eq!(buf.samples.len(), 500);
    }

    /// A device as `DeviceManager::add_device` builds it, minus the worker; returns the
    /// sender the worker would stream continuous batches into.
    fn test_device(
        name: &str,
        mode: CaptureMode,
    ) -> (
        FleaScopeDevice,
        tokio::sync::broadcast::Sender<ContinuousBatch>,
    ) {
        let config = crate::device::CaptureConfig {
            probe_multiplier: fleascope_rs::ProbeType::X1,
            mode,
        };
        let (config_tx, _) = tokio::sync::watch::channel(config.clone());
        let (_, status_rx) = tokio::sync::watch::channel(crate::device::WorkerStatus {
            running: true,
            connected: true,
            update_rate: 0.0,
            last_read: Instant::now(),
        });
        let (control_tx, _) = tokio::sync::mpsc::channel(1);
        let (_, notification_rx) = tokio::sync::mpsc::channel(1);
        let (waveform_tx, _) = tokio::sync::watch::channel(WaveformConfig::default());
        let (batch_tx, batch_rx) = tokio::sync::broadcast::channel(128);
        let (_, digital_batch_rx) = tokio::sync::mpsc::channel(1);
        let data = Arc::new(arc_swap::ArcSwap::from_pointee(crate::device::DeviceData {
            x_values: Vec::new(),
            data_points: Vec::new(),
            last_update: Instant::now(),
        }));
        let device = FleaScopeDevice::new(
            name.to_owned(),
            config_tx,
            data,
            status_rx,
            control_tx,
            notification_rx,
            config,
            waveform_tx,
            WaveformConfig::default(),
            batch_rx,
            digital_batch_rx,
        );
        (device, batch_tx)
    }

    /// The analog data `PlotArea::ui` draws for each of `devices` in one frame.
    fn frame(plot: &mut PlotArea, devices: &mut [FleaScopeDevice]) -> Vec<Vec<f64>> {
        plot.drop_stale_stream_buffers(devices);
        devices
            .iter_mut()
            .map(|device| {
                plot.get_analog_data(device)
                    .into_iter()
                    .flat_map(|(_, values)| values)
                    .collect()
            })
            .collect()
    }

    /// Returning to Continuous starts a new stream; the samples streamed before the
    /// switch to Triggered must not be drawn as if they directly preceded it.
    #[test]
    fn continuous_plot_restarts_after_triggered_capture() {
        let (device, tx) = test_device("scope", CaptureMode::Continuous {});
        let mut devices = [device];
        let mut plot = PlotArea::default();
        send_continuous_batch(&tx, Arc::new([1.0; 512]), false);
        assert!(frame(&mut plot, &mut devices)[0].contains(&1.0));

        devices[0].set_capture_mode(CaptureModeFlat::Triggered);
        frame(&mut plot, &mut devices);
        devices[0].set_capture_mode(CaptureModeFlat::Continuous);
        send_continuous_batch(&tx, Arc::new([5.0; 512]), false);
        let values = frame(&mut plot, &mut devices).remove(0);

        assert_ne!(values, [] as [f64; 0]);
        assert!(
            values.iter().all(|&v| (v - 5.0).abs() < f64::EPSILON),
            "old stream drawn: {values:?}"
        );
    }

    /// Batches still queued when the device left Continuous (sent after the plot last
    /// drained, or never drained while the analog channel was off) belong to the old
    /// stream and must not be drawn before the new one.
    #[test]
    fn batches_queued_before_triggered_capture_are_not_drawn() {
        let (device, tx) = test_device("scope", CaptureMode::Continuous {});
        let mut devices = [device];
        let mut plot = PlotArea::default();
        send_continuous_batch(&tx, Arc::new([1.0; 512]), false);
        frame(&mut plot, &mut devices);
        for _ in 0..200 {
            send_continuous_batch(&tx, Arc::new([2.0; 512]), false);
        }

        devices[0].set_capture_mode(CaptureModeFlat::Triggered);
        frame(&mut plot, &mut devices);
        devices[0].set_capture_mode(CaptureModeFlat::Continuous);
        send_continuous_batch(&tx, Arc::new([5.0; 512]), false);
        let values = frame(&mut plot, &mut devices).remove(0);

        assert_ne!(values, [] as [f64; 0]);
        assert!(
            values.iter().all(|&v| (v - 5.0).abs() < f64::EPSILON),
            "old stream drawn: {values:?}"
        );
    }

    /// A device that stays in Continuous keeps its stream from one frame to the next.
    #[test]
    fn continuous_plot_keeps_earlier_batches_across_frames() {
        let (device, tx) = test_device("scope", CaptureMode::Continuous {});
        let mut devices = [device];
        let mut plot = PlotArea::default();
        send_continuous_batch(&tx, Arc::new([1.0; 512]), false);
        frame(&mut plot, &mut devices);
        send_continuous_batch(&tx, Arc::new([5.0; 512]), false);
        let values = frame(&mut plot, &mut devices).remove(0);

        assert!(
            values.contains(&1.0) && values.contains(&5.0),
            "earlier batch not drawn: {values:?}"
        );
    }

    /// A device removed and added again under the same name streams into a new plot,
    /// also while another device keeps streaming.
    #[test]
    fn readded_device_does_not_inherit_the_removed_devices_stream() {
        let (device, tx) = test_device("scope", CaptureMode::Continuous {});
        let (other, _other_tx) = test_device("other", CaptureMode::Continuous {});
        let mut plot = PlotArea::default();
        send_continuous_batch(&tx, Arc::new([1.0; 512]), false);
        let mut devices = [device, other];
        frame(&mut plot, &mut devices);
        let [_, other] = devices;
        frame(&mut plot, &mut [other]);

        let (device, tx) = test_device("scope", CaptureMode::Continuous {});
        send_continuous_batch(&tx, Arc::new([5.0; 512]), false);
        let values = frame(&mut plot, &mut [device]).remove(0);

        assert_ne!(values, [] as [f64; 0]);
        assert!(
            values.iter().all(|&v| (v - 5.0).abs() < f64::EPSILON),
            "removed device's stream drawn: {values:?}"
        );
    }

    #[test]
    fn decimates_to_bin_means_without_partial_edge_bins() {
        // 1 kHz, 1 s window, 100 px: 10 samples per bin alternating 0/2.
        let mut buf = ContinuousBuffer::new(1000);
        let batch: Vec<f64> = (0..1000).map(|i| f64::from(i % 2) * 2.0).collect();
        buf.add_batch(&batch, false);

        let mut segments = buf.get_data_in_window(1.0, false, 100);
        assert_eq!(segments.len(), 1);
        let (times, values) = segments.remove(0);

        assert_eq!(times.len(), 98);
        assert!(times.windows(2).all(|w| w[0] < w[1]));
        assert!(values.iter().all(|&v| (v - 1.0).abs() < 1e-9));
    }

    /// The only segment of `channel` over a 1 s window.
    fn single_segment(buf: &DigitalStreamBuffer, channel: usize) -> (Vec<f64>, Vec<f64>) {
        let mut segments = buf.get_channel_segments(channel, 1.0);
        assert_eq!(segments.len(), 1, "D{channel} split into segments");
        segments.remove(0)
    }

    #[test]
    fn digital_decimation_keeps_single_sample_pulse() {
        // 100 kHz over 1 s: 48 samples per bin, fed in 56-sample packets.
        let mut buf = DigitalStreamBuffer::new();
        let mut samples = vec![0u16; 560];
        samples[200] = 0b1; // one-sample pulse on D0, inside the 5th bin
        for packet in samples.chunks(56) {
            buf.add_batch(0x1ff, 10, 0, packet);
        }

        let (times, d0) = single_segment(&buf, 0);
        let (_, d1) = single_segment(&buf, 1);

        // Bins span packets evenly: 560 / 48 = 11 full bins, the pulse bin drawn as an edge.
        assert_eq!(times.len(), 12);
        assert_eq!(d0.iter().filter(|&&v| v > 0.5).count(), 1);
        assert_eq!(d1.len(), 11);
        assert!(d1.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn channel_added_to_mask_has_no_history_before_it_was_sampled() {
        // 100 kHz; D1 is high throughout. 0.5 s streamed with mask 0x001, then 0.5 s with 0x003.
        let mut buf = DigitalStreamBuffer::new();
        for _ in 0..50_000 / 56 {
            buf.add_batch(0x001, 10, 0, &[0x001; 56]);
        }
        let restart = buf.last_t;
        for _ in 0..50_000 / 56 {
            buf.add_batch(0x003, 10, 0, &[0x003; 56]);
        }

        let (times, d1) = single_segment(&buf, 1);
        let (d0_times, _) = single_segment(&buf, 0);
        let cutoff = buf.last_t - 1.0;

        assert_ne!(times, [] as [f64; 0]);
        assert!(
            times.iter().all(|&t| t + cutoff >= restart),
            "D1 drawn before it was sampled"
        );
        assert!(d1.iter().all(|&v| v > 0.5), "D1 drawn low");
        // D0 was sampled by both streams, so its history before the restart stays.
        assert!(d0_times.first().is_some_and(|&t| t + cutoff < restart));
    }

    fn feed(buf: &mut DigitalStreamBuffer, channel_mask: u16, us_per_sample: u32, samples: &[u16]) {
        for packet in samples.chunks(56) {
            buf.add_batch(channel_mask, us_per_sample, 0, packet);
        }
    }

    /// 100 kHz; D0 always sampled. D1 sampled for 0.3 s, removed for 0.4 s, then
    /// re-added with `after_readd`. Returns the buffer and the removal and re-add times.
    fn d1_removed_and_readded(after_readd: &[u16]) -> (DigitalStreamBuffer, f64, f64) {
        let mut buf = DigitalStreamBuffer::new();
        feed(&mut buf, 0x003, 10, &vec![0x003; 30_000]);
        let removed = buf.last_t;
        feed(&mut buf, 0x001, 10, &vec![0x001; 40_000]);
        let readded = buf.last_t;
        feed(&mut buf, 0x003, 10, after_readd);
        (buf, removed, readded)
    }

    #[test]
    fn readded_channel_is_not_drawn_across_the_time_it_was_not_sampled() {
        let (buf, removed, readded) = d1_removed_and_readded(&vec![0x003; 30_000]);
        let cutoff = buf.last_t - 1.0;

        let segments = buf.get_channel_segments(1, 1.0);

        assert_eq!(
            segments.len(),
            2,
            "D1 bridged across the 0.4 s it was not sampled"
        );
        assert!(segments[0].0.last().is_some_and(|&t| t + cutoff < removed));
        assert!(
            segments[1]
                .0
                .first()
                .is_some_and(|&t| t + cutoff >= readded)
        );
    }

    #[test]
    fn edge_after_readd_does_not_start_from_the_level_before_removal() {
        // D1 was high before removal; after the re-add it is low for 60 samples, then rises.
        let mut after_readd = vec![0x003; 30_000];
        after_readd[..60].fill(0x001);
        let (buf, _, readded) = d1_removed_and_readded(&after_readd);
        let cutoff = buf.last_t - 1.0;

        let segments = buf.get_channel_segments(1, 1.0);
        let (times, d1) = &segments[1];

        assert!(times[0] + cutoff >= readded);
        assert!((times[0] - times[1]).abs() < 1e-12, "edge in the first bin");
        assert!(d1[0] < 0.5 && d1[1] > 0.5, "rising edge drawn as falling");
    }

    #[test]
    fn falling_edge_right_after_readd_is_drawn_falling() {
        // After the re-add D1 is high for 60 samples, then falls and stays low.
        let mut after_readd = vec![0x001; 30_000];
        after_readd[..60].fill(0x003);
        let (buf, _, readded) = d1_removed_and_readded(&after_readd);
        let cutoff = buf.last_t - 1.0;

        let segments = buf.get_channel_segments(1, 1.0);
        let (times, d1) = &segments[1];

        assert!(times[0] + cutoff >= readded);
        assert!((times[0] - times[1]).abs() < 1e-12, "edge in the first bin");
        assert!(d1[0] > 0.5 && d1[1] < 0.5, "falling edge drawn as rising");
    }

    // Where the bins don't show which level a segment's first edge starts from, it
    // keeps the LOW start it had before the direction was read from the next bin.

    #[test]
    fn first_edge_after_readd_starts_low_when_the_next_bin_toggles_too() {
        // After the re-add D1 is high, low from sample 60 to 100, then high again:
        // both the first and the second re-added bin toggle.
        let mut after_readd = vec![0x003; 30_000];
        after_readd[60..100].fill(0x001);
        let (buf, _, _) = d1_removed_and_readded(&after_readd);

        let segments = buf.get_channel_segments(1, 1.0);
        let (times, d1) = &segments[1];

        assert!((times[0] - times[1]).abs() < 1e-12, "edge in the first bin");
        assert_eq!(d1[..2], [0.0, 1.0]);
    }

    #[test]
    fn first_edge_after_readd_starts_low_when_the_next_bin_is_not_sampled() {
        // D1 is re-added for 80 samples only (high, then low from sample 60) and
        // removed again, so the segment is a single toggled bin.
        let mut after_readd = vec![0x003; 80];
        after_readd[60..].fill(0x001);
        let (mut buf, _, _) = d1_removed_and_readded(&after_readd);
        feed(&mut buf, 0x001, 10, &vec![0x001; 20_000]);

        let segments = buf.get_channel_segments(1, 1.0);

        assert_eq!(segments.len(), 2);
        assert_eq!(segments[1].1, [0.0, 1.0]);
    }

    #[test]
    fn free_run_digital_samples_wait_for_a_measured_rate() {
        let mut buf = DigitalStreamBuffer::new();
        buf.add_batch(0x1ff, 0, 0, &[0b1; 56]);

        assert!(buf.sample_rate_hz == 0.0, "no rate is known yet");
        assert_eq!(buf.get_channel_segments(0, 1.0), []);
    }

    #[test]
    fn packets_queued_before_a_rate_change_keep_their_own_sample_interval() {
        // 100 kHz stream; the slider moves to 8738 us while 5 packets are still queued,
        // then the restarted stream delivers one packet at the new interval.
        let mut buf = DigitalStreamBuffer::new();
        feed(&mut buf, 0x1ff, 10, &[0b1; 30 * 56]);
        let before = buf.last_t;
        feed(&mut buf, 0x1ff, 10, &[0; 5 * 56]);

        let advanced = buf.last_t - before;
        assert!(
            (advanced - 280e-5).abs() < 1e-9,
            "280 samples at 10 us advanced the time axis by {advanced} s"
        );
        let before = buf.last_t;
        feed(&mut buf, 0x1ff, 8738, &[0; 56]);
        let advanced = buf.last_t - before;
        assert!(
            (advanced - 56.0 * 8738e-6).abs() < 1e-9,
            "56 samples at 8738 us advanced the time axis by {advanced} s"
        );
    }

    #[test]
    fn dropped_digital_packets_leave_a_gap() {
        // 100 kHz; D0 is high for 0.3 s, then 0.2 s of samples are dropped while D0
        // goes low, then 0.3 s low arrives.
        let mut buf = DigitalStreamBuffer::new();
        feed(&mut buf, 0x001, 10, &vec![0x001; 30_016]);
        let lost = 20_000;
        buf.add_batch(0x001, 10, lost, &[0; 56]);
        feed(&mut buf, 0x001, 10, &vec![0; 29_928]);

        let segments = buf.get_channel_segments(0, 1.0);

        assert_eq!(
            segments.len(),
            2,
            "the drop must split D0 into two segments"
        );
        let (before, high) = &segments[0];
        let (after, low) = &segments[1];
        assert!(high.iter().all(|&v| v > 0.5) && low.iter().all(|&v| v < 0.5));
        let gap = after[0] - before.last().unwrap();
        assert!(gap >= lost as f64 * 10e-6, "gap of only {gap} s");
        assert!(
            (buf.last_t - 0.8).abs() < 1e-9,
            "the time axis must count the dropped samples: {} s",
            buf.last_t
        );
    }

    /// Streams free-run (`us_per_sample` 0) packets of `sample` on D0 for `duration`,
    /// one per millisecond, the first one reporting `lost` dropped samples.
    /// Returns how many packets arrived before a rate was measured, and that rate.
    fn feed_free_run_for(
        buf: &mut DigitalStreamBuffer,
        sample: u16,
        lost: usize,
        duration: std::time::Duration,
    ) -> (usize, f64) {
        let start = Instant::now();
        let mut lost = lost;
        let mut unmeasured = 0;
        let mut first_rate = 0.0;
        while start.elapsed() < duration {
            buf.add_batch(0x001, 0, std::mem::take(&mut lost), &[sample; 56]);
            if first_rate == 0.0 {
                first_rate = buf.sample_rate_hz;
                unmeasured += usize::from(first_rate == 0.0);
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        (unmeasured, first_rate)
    }

    #[test]
    fn dropped_free_run_packets_leave_a_gap_after_a_long_stall() {
        // A stall longer than the rate window forgets the free-run rate, so the batch
        // reporting the drop arrives while no rate is known.
        let mut buf = DigitalStreamBuffer::new();
        feed_free_run_for(&mut buf, 0x001, 0, std::time::Duration::from_millis(700));
        std::thread::sleep(std::time::Duration::from_millis(600));
        let lost = 20_000;
        let (unmeasured, rate) =
            feed_free_run_for(&mut buf, 0, lost, std::time::Duration::from_millis(700));

        let segments = buf.get_channel_segments(0, 100.0);

        assert_eq!(
            segments.len(),
            2,
            "the drop must split D0 into two segments"
        );
        assert!(segments[0].1.iter().all(|&v| v > 0.5));
        assert!(segments[1].1.iter().all(|&v| v < 0.5));
        // The packets received while the rate was re-measured are not drawn either.
        assert!(unmeasured > 0 && rate > 0.0);
        let gap = segments[1].0[0] - segments[0].0.last().unwrap();
        let expected = (lost + unmeasured * 56) as f64 / rate;
        assert!(
            gap >= expected - 1e-9,
            "gap of {gap} s, but {lost} dropped and {unmeasured} unplaced packets at {rate} Hz take {expected} s"
        );
    }

    #[test]
    fn unmeasured_free_run_samples_are_not_spaced_at_the_next_streams_interval() {
        // The slider leaves MAX before a free-run rate was measured; the restarted
        // stream delivers one packet at 8738 us.
        let mut buf = DigitalStreamBuffer::new();
        feed(&mut buf, 0x001, 0, &[0x001; 5 * 56]);
        assert!(buf.sample_rate_hz == 0.0, "no rate is known yet");
        let before = buf.last_t;
        feed(&mut buf, 0x001, 8738, &[0; 56]);

        let advanced = buf.last_t - before;
        assert!(
            (advanced - 56.0 * 8738e-6).abs() < 1e-9,
            "56 samples at 8738 us advanced the time axis by {advanced} s"
        );
    }

    type DigitalBatchTx = tokio::sync::mpsc::Sender<(u16, u32, usize, Vec<u16>)>;

    /// The UI side of a device in digital-stream mode with `channel_mask` selected and
    /// no worker behind it, plus the sender the worker streams its batches into.
    fn digital_stream_device(channel_mask: u16) -> (FleaScopeDevice, DigitalBatchTx) {
        use crate::device::{CaptureConfig, CaptureMode, DeviceData, WaveformConfig, WorkerStatus};
        use tokio::sync::{broadcast, mpsc, watch};

        let (config_tx, _) = watch::channel(CaptureConfig {
            probe_multiplier: fleascope_rs::ProbeType::X1,
            mode: CaptureMode::DigitalStream {
                channel_mask,
                us_per_sample: 10,
            },
        });
        let (_, status_rx) = watch::channel(WorkerStatus {
            running: true,
            connected: true,
            update_rate: 0.0,
            last_read: Instant::now(),
        });
        let (control_tx, _) = mpsc::channel(1);
        let (_, notification_rx) = mpsc::channel(1);
        let (waveform_tx, _) = watch::channel(WaveformConfig::default());
        let (_, batch_rx) = broadcast::channel(1);
        let (digital_tx, digital_rx) = mpsc::channel(10_000);
        let data = Arc::new(arc_swap::ArcSwap::new(Arc::new(DeviceData {
            x_values: Vec::new(),
            data_points: Vec::new(),
            last_update: Instant::now(),
        })));
        let mut device = FleaScopeDevice::new(
            "scope".to_owned(),
            config_tx.clone(),
            data,
            status_rx,
            control_tx,
            notification_rx,
            config_tx.borrow().clone(),
            waveform_tx,
            WaveformConfig::default(),
            batch_rx,
            digital_rx,
        );
        device.set_digital_stream_channel_mask(channel_mask);
        (device, digital_tx)
    }

    /// Streams `samples` at 100 kHz in 56-sample packets decoded with `stream_mask`.
    fn stream(tx: &DigitalBatchTx, stream_mask: u16, samples: &[u16]) {
        for packet in samples.chunks(56) {
            tx.try_send((stream_mask, 10, 0, packet.to_vec())).unwrap();
        }
    }

    #[test]
    fn digital_stream_plot_shows_only_selected_and_enabled_channels() {
        // D0-D3 still arrive (queued before D3 was deselected); D2 is switched off.
        let (mut device, tx) = digital_stream_device(0x007);
        device.set_digital_enabled(2, false);
        stream(&tx, 0x00f, &[0x00f; 5600]);

        let channels =
            PlotArea::get_digital_stream_data(&mut device).expect("D0 and D1 are active");

        let drawn: Vec<bool> = channels
            .iter()
            .map(|segments| !segments.is_empty())
            .collect();
        assert_eq!(
            drawn,
            [true, true, false, false, false, false, false, false, false]
        );
    }

    #[test]
    fn digital_stream_plot_has_nothing_to_draw_without_a_selected_enabled_channel() {
        let (mut device, tx) = digital_stream_device(0x001);
        device.set_digital_enabled(0, false);
        stream(&tx, 0x001, &[0x001; 560]);
        assert!(PlotArea::get_digital_stream_data(&mut device).is_none());

        // A single selected channel above D0 is enough.
        let (mut device, tx) = digital_stream_device(0x002);
        stream(&tx, 0x002, &[0x002; 560]);
        assert!(PlotArea::get_digital_stream_data(&mut device).is_some());
    }

    /// The D0 levels `PlotArea::ui` draws for a device in digital-stream mode in one frame.
    fn digital_stream_frame(plot: &mut PlotArea, device: &mut FleaScopeDevice) -> Vec<f64> {
        plot.drop_stale_stream_buffers(std::slice::from_mut(device));
        PlotArea::get_digital_stream_data(device)
            .expect("D0 is active")
            .swap_remove(0)
            .into_iter()
            .flat_map(|(_, levels)| levels)
            .collect()
    }

    /// Returning to Digital Stream starts a new stream; the samples streamed before the
    /// switch to Triggered must not be drawn as if they directly preceded it.
    #[test]
    fn digital_stream_plot_restarts_after_triggered_capture() {
        let (mut device, tx) = digital_stream_device(0x001);
        let mut plot = PlotArea::default();
        // Not a whole number of bins, so the old stream also leaves a pending one.
        stream(&tx, 0x001, &[0x001; 5600]);
        assert!(digital_stream_frame(&mut plot, &mut device).contains(&1.0));

        device.set_capture_mode(CaptureModeFlat::Triggered);
        plot.drop_stale_stream_buffers(std::slice::from_mut(&mut device));
        device.set_capture_mode(CaptureModeFlat::DigitalStream);
        stream(&tx, 0x001, &[0; 5600]);
        let levels = digital_stream_frame(&mut plot, &mut device);

        assert_ne!(levels, [] as [f64; 0]);
        assert!(
            levels.iter().all(|&v| v < 0.5),
            "old stream drawn: {levels:?}"
        );
    }

    /// Batches still queued when the device left Digital Stream belong to the old stream
    /// and must not be drawn before the new one.
    #[test]
    fn digital_batches_queued_before_continuous_capture_are_not_drawn() {
        let (mut device, tx) = digital_stream_device(0x001);
        let mut plot = PlotArea::default();
        stream(&tx, 0x001, &[0x001; 5600]);

        device.set_capture_mode(CaptureModeFlat::Continuous);
        plot.drop_stale_stream_buffers(std::slice::from_mut(&mut device));
        device.set_capture_mode(CaptureModeFlat::DigitalStream);
        stream(&tx, 0x001, &[0; 5600]);
        let levels = digital_stream_frame(&mut plot, &mut device);

        assert_ne!(levels, [] as [f64; 0]);
        assert!(
            levels.iter().all(|&v| v < 0.5),
            "old stream drawn: {levels:?}"
        );
    }

    #[test]
    fn digital_stream_keeps_twice_the_display_window_of_history() {
        // 2.5 s streamed into the default 1 s window.
        let (mut device, tx) = digital_stream_device(0x001);
        for _ in 0..5 {
            stream(&tx, 0x001, &vec![0x001; 50_008]);
            PlotArea::get_digital_stream_data(&mut device);
        }

        let buffer = &device.digital_stream_buffer;
        let oldest = buffer.bins.front().unwrap().t;
        let kept = buffer.last_t - oldest;
        assert!((1.99..=2.0).contains(&kept), "kept {kept} s of history");
    }
}

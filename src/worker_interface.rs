//! The UI side of a device: [`FleaScopeDevice`] holds the user's settings and the
//! sending ends of the channels to its worker task (see [`crate::device_worker`]).
//!
//! Setters change the local settings and push them to the worker; they never wait for
//! it. Status is read from the worker's `watch` channel, which only the worker writes.
//! A failed send means the worker has stopped or its command queue is full: control
//! sends are logged, the calibration methods return the error for the UI to show. A
//! disconnected worker keeps receiving until removal, so it can answer calibration
//! requests itself. Dropping the device closes its channels, which tells the worker to
//! shut down.

use anyhow::Result;
use arc_swap::ArcSwap;
use fleascope_rs::{ProbeType, Waveform};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch::{self, Sender};

use crate::device::{
    CaptureConfig, CaptureMode, ControlCommand, DeviceData, MAX_DIGITAL_US_PER_SAMPLE,
    MAX_TIME_FRAME, MIN_TIME_FRAME, Notification, TriggerConfig, TriggeredCaptureConfig,
    WaveformConfig, WorkerStatus,
};
use crate::device_worker::ContinuousBatch;
use crate::plot_area::DigitalStreamBuffer;

#[derive(Clone)]
pub struct ContinuousCaptureConfig {
    pub buffer_time: f64,
}

#[derive(Copy, Clone, PartialEq)]
pub enum CaptureModeFlat {
    Triggered,
    Continuous,
    DigitalStream,
}

pub struct FleaScopeDevice {
    pub name: String,
    pub data: Arc<ArcSwap<DeviceData>>, // Changed to Arc<ArcSwap> for sharing between threads
    status_rx: watch::Receiver<WorkerStatus>, // Worker state, published by the worker loop only
    analog_enabled: bool,               // Whether the analog channel is shown
    digital_enabled: [bool; 9],         // Whether D0..D8 are shown, indexed by bit
    probe_multiplier: ProbeType,        // Probe selection
    waveform_config: WaveformConfig,    // Waveform generator configuration
    config_change_tx: watch::Sender<CaptureConfig>, // Channel for configuration changes
    control_signal_tx: tokio::sync::mpsc::Sender<ControlCommand>, // Channel for calibration commands
    pub notification_rx: tokio::sync::mpsc::Receiver<Notification>, // Channel for calibration results
    waveform_tx: Sender<WaveformConfig>, // Channel for waveform configuration
    pub batch_rx: tokio::sync::broadcast::Receiver<ContinuousBatch>, // Channel for continuous batches
    pub digital_batch_rx: tokio::sync::mpsc::Receiver<(u16, u32, usize, Vec<u16>)>, // Channel for digital-stream batches with their channel mask, sample interval and samples dropped before them
    triggered_config: TriggeredCaptureConfig,
    continuous_config: ContinuousCaptureConfig,
    capture_mode: CaptureModeFlat,
    digital_stream_channel_mask: u16,
    digital_stream_sample_interval_us: u32,
    digital_stream_buffer_window_s: f64,
    /// Fed from `digital_batch_rx` by the plot area; also holds the live measured rate.
    pub digital_stream_buffer: DigitalStreamBuffer,
    pub wrap: bool,
}

impl FleaScopeDevice {
    pub fn new(
        name: String,
        config_change_tx: Sender<CaptureConfig>,
        data: Arc<ArcSwap<DeviceData>>,
        status_rx: watch::Receiver<WorkerStatus>,
        calibration_tx: tokio::sync::mpsc::Sender<ControlCommand>,
        notification_rx: tokio::sync::mpsc::Receiver<Notification>,
        initial_config: CaptureConfig,
        waveform_tx: Sender<WaveformConfig>,
        initial_waveform: WaveformConfig,
        batch_rx: tokio::sync::broadcast::Receiver<ContinuousBatch>,
        digital_batch_rx: tokio::sync::mpsc::Receiver<(u16, u32, usize, Vec<u16>)>,
    ) -> Self {
        let mut triggered_config = TriggeredCaptureConfig::default();
        let continuous_config = ContinuousCaptureConfig { buffer_time: 1.0 };
        let mode = match initial_config.mode {
            CaptureMode::Triggered(t) => {
                triggered_config = t;
                CaptureModeFlat::Triggered
            }
            CaptureMode::Continuous => CaptureModeFlat::Continuous,
            CaptureMode::DigitalStream { .. } => CaptureModeFlat::DigitalStream,
        };
        Self {
            name,
            data,
            status_rx,
            analog_enabled: true, // All channels enabled by default
            digital_enabled: [true; 9],
            triggered_config,
            continuous_config,
            capture_mode: mode,
            digital_stream_channel_mask: 0x1ff, // all channels by default
            digital_stream_sample_interval_us: 10, // 100 ksps default
            digital_stream_buffer_window_s: 1.0, // 1 s window default
            digital_stream_buffer: DigitalStreamBuffer::new(),
            probe_multiplier: initial_config.probe_multiplier,
            waveform_config: initial_waveform,
            config_change_tx,
            control_signal_tx: calibration_tx,
            notification_rx,
            waveform_tx,
            batch_rx,
            digital_batch_rx,
            wrap: true,
        }
    }

    /// Current worker state (running / connected / update rate).
    pub fn status(&self) -> WorkerStatus {
        *self.status_rx.borrow()
    }

    /// How old the data shown for the capture mode is: a triggered capture counts from
    /// when it was stored, a stream from the last batch the worker read.
    pub fn data_age(&self) -> Duration {
        match self.capture_mode {
            CaptureModeFlat::Triggered => self.data.load().last_update.elapsed(),
            CaptureModeFlat::Continuous | CaptureModeFlat::DigitalStream => {
                self.status_rx.borrow().last_read.elapsed()
            }
        }
    }

    /// Signal that configuration has changed and data generation should restart
    fn signal_config_change(&self) {
        let cm = match self.capture_mode {
            CaptureModeFlat::Triggered => CaptureMode::Triggered(self.triggered_config.clone()),
            CaptureModeFlat::Continuous => CaptureMode::Continuous,
            CaptureModeFlat::DigitalStream => CaptureMode::DigitalStream {
                channel_mask: self.digital_stream_channel_mask,
                us_per_sample: self.digital_stream_sample_interval_us,
            },
        };
        let config = CaptureConfig {
            probe_multiplier: self.probe_multiplier,
            mode: cm,
        };
        if let Err(e) = self.config_change_tx.send(config) {
            tracing::error!("Failed to send config change signal: {}", e);
        }
    }

    fn send_control(&self, command: ControlCommand) {
        if let Err(e) = self.control_signal_tx.try_send(command) {
            tracing::error!("Failed to send control command: {}", e);
        }
    }

    pub fn pause(&mut self) {
        self.send_control(ControlCommand::Pause);
    }

    pub fn resume(&mut self) {
        self.send_control(ControlCommand::Resume);
    }

    pub fn set_waveform(&mut self, waveform_type: Waveform, frequency_hz: i32) {
        self.waveform_config.waveform_type = waveform_type;
        self.waveform_config.frequency_hz = frequency_hz.clamp(10, 4000);
        self.waveform_config.enabled = true;
        if let Err(e) = self.waveform_tx.send(self.waveform_config.clone()) {
            tracing::error!("Failed to send waveform configuration: {}", e);
        }
    }

    pub fn set_probe_multiplier(&mut self, multiplier: ProbeType) {
        self.probe_multiplier = multiplier;
        // The digital stream reads no analog samples, so the probe does not affect it.
        if self.capture_mode != CaptureModeFlat::DigitalStream {
            self.signal_config_change();
        }
    }

    pub fn set_trigger_config(&mut self, trigger_config: TriggerConfig) {
        tracing::debug!("Setting trigger config: {:?}", trigger_config);
        self.triggered_config.trigger_config = trigger_config;
        self.signal_config_change();
    }

    pub fn get_capture_mode(&self) -> CaptureModeFlat {
        self.capture_mode
    }

    pub fn get_continuous_config(&self) -> ContinuousCaptureConfig {
        self.continuous_config.clone()
    }

    pub fn get_triggered_config(&self) -> TriggeredCaptureConfig {
        self.triggered_config.clone()
    }

    pub fn get_waveform_config(&self) -> WaveformConfig {
        self.waveform_config.clone()
    }

    pub fn get_probe_multiplier(&self) -> ProbeType {
        self.probe_multiplier
    }

    pub fn get_mut_buffer_time_handle(&mut self) -> &mut f64 {
        &mut self.continuous_config.buffer_time
    }

    pub fn set_capture_mode(&mut self, mode: CaptureModeFlat) {
        self.capture_mode = mode;
        self.signal_config_change();
    }

    pub fn is_analog_enabled(&self) -> bool {
        self.analog_enabled
    }

    pub fn set_analog_enabled(&mut self, enabled: bool) {
        self.analog_enabled = enabled;
    }

    /// Whether digital channel `D{ch}` is shown.
    pub fn is_digital_enabled(&self, ch: usize) -> bool {
        self.digital_enabled[ch]
    }

    /// Shows or hides digital channel `D{ch}`.
    pub fn set_digital_enabled(&mut self, ch: usize, enabled: bool) {
        self.digital_enabled[ch] = enabled;
    }

    pub fn any_digital_enabled(&self) -> bool {
        self.digital_enabled.contains(&true)
    }

    pub fn all_digital_enabled(&self) -> bool {
        !self.digital_enabled.contains(&false)
    }

    pub fn set_all_digital_enabled(&mut self, enabled: bool) {
        self.digital_enabled = [enabled; 9];
    }

    pub fn set_time_frame(&mut self, time_frame: f64) {
        // Clamp time frame to valid range: 122μs to 3.49s
        self.triggered_config.time_frame = time_frame.clamp(MIN_TIME_FRAME, MAX_TIME_FRAME);
        if self.capture_mode == CaptureModeFlat::Triggered {
            self.signal_config_change();
        }
    }

    pub fn get_digital_stream_channel_mask(&self) -> u16 {
        self.digital_stream_channel_mask
    }

    pub fn set_digital_stream_channel_mask(&mut self, mask: u16) {
        self.digital_stream_channel_mask = mask & 0x1ff;
        if self.capture_mode == CaptureModeFlat::DigitalStream {
            self.signal_config_change();
        }
    }

    pub fn get_digital_stream_sample_interval_us(&self) -> u32 {
        self.digital_stream_sample_interval_us
    }

    pub fn set_digital_stream_sample_interval_us(&mut self, us: u32) {
        self.digital_stream_sample_interval_us = us.min(MAX_DIGITAL_US_PER_SAMPLE);
        if self.capture_mode == CaptureModeFlat::DigitalStream {
            self.signal_config_change();
        }
    }

    pub fn get_digital_stream_buffer_window_s(&self) -> f64 {
        self.digital_stream_buffer_window_s
    }

    pub fn get_mut_digital_stream_buffer_window_s(&mut self) -> &mut f64 {
        &mut self.digital_stream_buffer_window_s
    }

    /// Send 0V calibration command (non-blocking)
    pub fn start_calibrate_0v(&self) -> Result<(), anyhow::Error> {
        self.control_signal_tx
            .try_send(ControlCommand::Calibrate0V(self.probe_multiplier))
            .map_err(|e| anyhow::anyhow!("Failed to send calibration command: {e}"))
    }

    /// Send 3V calibration command (non-blocking)  
    pub fn start_calibrate_3v(&self) -> Result<(), anyhow::Error> {
        self.control_signal_tx
            .try_send(ControlCommand::Calibrate3V(self.probe_multiplier))
            .map_err(|e| anyhow::anyhow!("Failed to send calibration command: {e}"))
    }

    /// Send store calibration command (non-blocking)
    pub fn start_store_calibration(&self) -> Result<(), anyhow::Error> {
        self.control_signal_tx
            .try_send(ControlCommand::StoreCalibration())
            .map_err(|e| anyhow::anyhow!("Failed to send storage command: {e}"))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::device::DeviceData;
    use std::time::Instant;

    /// A device in `mode`, with the receiver the worker watches for config changes.
    pub(crate) fn device_in(
        mode: CaptureMode,
    ) -> (FleaScopeDevice, watch::Receiver<CaptureConfig>) {
        let (_status_tx, status_rx) = watch::channel(WorkerStatus {
            running: true,
            connected: true,
            update_rate: 0.0,
            last_read: Instant::now(),
        });
        let data = Arc::new(ArcSwap::new(Arc::new(DeviceData {
            x_values: Vec::new(),
            data_points: Vec::new(),
            last_update: Instant::now(),
        })));
        device_on(mode, data, status_rx)
    }

    /// A device in `mode` showing a worker's `data` and status, with the receiver the
    /// worker watches for config changes.
    pub(crate) fn device_on(
        mode: CaptureMode,
        data: Arc<ArcSwap<DeviceData>>,
        status_rx: watch::Receiver<WorkerStatus>,
    ) -> (FleaScopeDevice, watch::Receiver<CaptureConfig>) {
        let initial_config = CaptureConfig {
            probe_multiplier: ProbeType::X1,
            mode,
        };
        let (config_tx, mut config_rx) = watch::channel(initial_config.clone());
        let (control_tx, _control_rx) = tokio::sync::mpsc::channel(1);
        let (_notification_tx, notification_rx) = tokio::sync::mpsc::channel(1);
        let (waveform_tx, _waveform_rx) = watch::channel(WaveformConfig::default());
        let (_batch_tx, batch_rx) = tokio::sync::broadcast::channel(1);
        let (_digital_tx, digital_rx) = tokio::sync::mpsc::channel(1);
        let device = FleaScopeDevice::new(
            "test".into(),
            config_tx,
            data,
            status_rx,
            control_tx,
            notification_rx,
            initial_config,
            waveform_tx,
            WaveformConfig::default(),
            batch_rx,
            digital_rx,
        );
        config_rx.mark_unchanged();
        (device, config_rx)
    }

    fn triggered() -> CaptureMode {
        CaptureMode::Triggered(TriggeredCaptureConfig::default())
    }

    fn digital_stream() -> CaptureMode {
        CaptureMode::DigitalStream {
            channel_mask: 0x1ff,
            us_per_sample: 10,
        }
    }

    fn time_frame(config: &CaptureConfig) -> Option<f64> {
        match config.mode {
            CaptureMode::Triggered(TriggeredCaptureConfig { time_frame, .. }) => Some(time_frame),
            _ => None,
        }
    }

    /// AGE in the control panel shows how old the data on screen is: the triggered
    /// capture in `DeviceData`, or the stream's batches, which never reach it.
    #[test]
    fn data_age_follows_the_data_the_mode_shows() {
        let captured = Instant::now().checked_sub(Duration::from_secs(10)).unwrap();
        for (mode, age_s) in [
            (triggered(), 10),
            (CaptureMode::Continuous {}, 0),
            (digital_stream(), 0),
        ] {
            let (_status_tx, status_rx) = watch::channel(WorkerStatus {
                running: true,
                connected: true,
                update_rate: 0.0,
                last_read: Instant::now(),
            });
            let data = Arc::new(ArcSwap::from_pointee(DeviceData {
                x_values: Vec::new(),
                data_points: Vec::new(),
                last_update: captured,
            }));
            let (device, _config_rx) = device_on(mode.clone(), data, status_rx);
            assert_eq!(
                device.data_age().as_secs(),
                age_s,
                "AGE of a {mode:?} device"
            );
        }
    }

    #[test]
    fn analog_channel_visibility_toggles() {
        let (mut device, _config_rx) = device_in(CaptureMode::Continuous {});
        assert!(device.is_analog_enabled());
        device.set_analog_enabled(false);
        assert!(!device.is_analog_enabled());
        device.set_analog_enabled(true);
        assert!(device.is_analog_enabled());
    }

    #[test]
    fn digital_channel_visibility_is_tracked_per_channel() {
        let (mut device, _config_rx) = device_in(CaptureMode::Continuous {});
        assert!(device.all_digital_enabled());
        assert!(device.any_digital_enabled());

        // Hiding one channel leaves the others, and the analog channel, shown.
        device.set_digital_enabled(3, false);
        assert!(!device.is_digital_enabled(3));
        assert!(device.is_digital_enabled(2) && device.is_digital_enabled(4));
        assert!(device.is_analog_enabled());
        assert!(!device.all_digital_enabled());
        assert!(device.any_digital_enabled());

        device.set_all_digital_enabled(false);
        assert!(!device.any_digital_enabled());
        assert!(!device.all_digital_enabled());

        // A single shown channel (the last one, D8) counts as "any".
        device.set_digital_enabled(8, true);
        assert!(device.any_digital_enabled());
        assert!(!device.all_digital_enabled());

        device.set_all_digital_enabled(true);
        assert!(device.all_digital_enabled());
        assert!((0..9).all(|ch| device.is_digital_enabled(ch)));
    }

    #[test]
    fn time_frame_restarts_only_triggered_captures() {
        for mode in [CaptureMode::Continuous {}, digital_stream()] {
            let (mut device, config_rx) = device_in(mode.clone());
            device.set_time_frame(0.5);
            assert!(
                !config_rx.has_changed().unwrap(),
                "the time frame must not restart a {mode:?} stream"
            );
        }

        let (mut device, mut config_rx) = device_in(triggered());
        device.set_time_frame(0.5);
        assert!(config_rx.has_changed().unwrap());
        assert_eq!(time_frame(&config_rx.borrow_and_update()), Some(0.5));
    }

    #[test]
    fn time_frame_set_outside_triggered_mode_applies_on_switch() {
        let (mut device, mut config_rx) = device_in(CaptureMode::Continuous {});
        device.set_time_frame(0.5);
        device.set_capture_mode(CaptureModeFlat::Triggered);
        assert_eq!(time_frame(&config_rx.borrow_and_update()), Some(0.5));
    }

    #[test]
    fn probe_restarts_only_analog_captures() {
        let (mut device, config_rx) = device_in(digital_stream());
        device.set_probe_multiplier(ProbeType::X10);
        assert!(
            !config_rx.has_changed().unwrap(),
            "the probe must not restart a digital stream"
        );

        for mode in [triggered(), CaptureMode::Continuous {}] {
            let (mut device, mut config_rx) = device_in(mode.clone());
            device.set_probe_multiplier(ProbeType::X10);
            assert!(
                config_rx.has_changed().unwrap(),
                "the probe must restart a {mode:?} capture"
            );
            assert!(matches!(
                config_rx.borrow_and_update().probe_multiplier,
                ProbeType::X10
            ));
        }
    }
}

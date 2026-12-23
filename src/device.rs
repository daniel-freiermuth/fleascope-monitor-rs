//! Device registry and the types shared between the UI and the worker tasks.
//!
//! [`DeviceManager::add_device`] connects to a scope, creates every channel between the
//! UI-side [`FleaScopeDevice`] and its [`FleaWorker`], and spawns the worker on tokio.
//! [`DeviceManager::remove_device`] stops the worker by dropping the device handle,
//! which closes its channels; the worker owns the scope and tears it down itself.

use arc_swap::ArcSwap;
use fleascope_rs::{
    AnalogTrigger, AnalogTriggerBuilder, BitState, DigitalTrigger, FleaConnector,
    FleaConnectorError, IdleFleaScope, ProbeType, Waveform,
};
use std::{sync::Arc, time::Instant};
use tokio::sync::watch;

use crate::{
    device_worker::{FleaWorker, port_attached},
    worker_interface::FleaScopeDevice,
};

// Time frame constants for consistent validation
pub const MIN_TIME_FRAME: f64 = 0.000_122; // 122μs
pub const MAX_TIME_FRAME: f64 = 3.49; // 3.49s
/// Longest digital-stream sample interval the firmware honours: its timer clamps
/// anything slower to ~114 Hz (see `IdleFleaScope::compute_n_samples_per_packet`).
pub const MAX_DIGITAL_US_PER_SAMPLE: u32 = 8738;

#[derive(Default)]
pub struct DeviceManager {
    devices: Vec<FleaScopeDevice>,
}

impl DeviceManager {
    pub fn add_device(&mut self, hostname: String) -> Result<(), FleaConnectorError> {
        let (scope, x1, x10) = IdleFleaScope::connect(Some(&hostname), None, true)?;
        // `connect` opened the first port enumerated under this name. The worker watches
        // that port; a quick unplug and replug gets a new port while the dead one is open.
        let port = FleaConnector::get_available_devices(Some(&hostname))?
            .next()
            .ok_or_else(|| FleaConnectorError::DeviceNotFound {
                name: hostname.clone(),
            })?
            .port;
        let initial_config = CaptureConfig {
            probe_multiplier: ProbeType::X1,
            mode: CaptureMode::Triggered(TriggeredCaptureConfig::default()),
        };
        let initial_waveform = WaveformConfig::default();

        let (capture_config_tx, capture_config_rx) = watch::channel(initial_config.clone());
        let (waveform_tx, waveform_rx) = watch::channel(initial_waveform.clone());

        // Create calibration channels
        let (calibration_tx, calibration_rx) = tokio::sync::mpsc::channel::<ControlCommand>(32);
        let (notification_tx, notification_rx) = tokio::sync::mpsc::channel::<Notification>(32);

        // Create continuous batch streaming channel (bounded to prevent unbounded memory growth
        // when UI rendering falls behind the capture rate). Once full, each new batch
        // overwrites the oldest and the plot learns how many it lost.
        let (batch_tx, batch_rx) = tokio::sync::broadcast::channel(128);
        // Digital packets hold only a few dozen samples, so allow many more in flight.
        // Each carries the channel mask it was decoded with, the sample interval
        // it was streamed at and how many samples were dropped right before it.
        let (digital_batch_tx, digital_batch_rx) =
            tokio::sync::mpsc::channel::<(u16, u32, usize, Vec<u16>)>(1024);

        let (status_tx, status_rx) = watch::channel(WorkerStatus {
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

        let mut worker = FleaWorker {
            data: data.clone(),
            status_tx,
            config_change_rx: capture_config_rx,
            control_rx: calibration_rx,
            notification_tx,
            x1,
            x10,
            waveform_rx, // Channel for waveform configuration
            batch_tx,
            digital_batch_tx,
            device_present: Box::new(move || port_attached(&port)),
        };

        let device = FleaScopeDevice::new(
            hostname,
            capture_config_tx,
            data,
            status_rx,
            calibration_tx,
            notification_rx,
            initial_config,
            waveform_tx,
            initial_waveform,
            batch_rx,
            digital_batch_rx,
        );
        let _handle = tokio::spawn(async move { worker.run(scope).await });

        self.devices.push(device);
        Ok(())
    }

    pub fn get_devices(&self) -> &[FleaScopeDevice] {
        &self.devices
    }

    pub fn get_devices_mut(&mut self) -> &mut [FleaScopeDevice] {
        &mut self.devices
    }

    pub fn remove_device(&mut self, index: usize) {
        if index < self.devices.len() {
            // Dropping the device closes the worker's channels, which stops it.
            self.devices.remove(index);
        } else {
            tracing::error!(
                "Cannot remove device {}: only {} devices",
                index,
                self.devices.len()
            );
        }
    }
}

#[derive(Debug, Clone)]
pub enum CaptureMode {
    Triggered(TriggeredCaptureConfig),
    Continuous,
    DigitalStream {
        channel_mask: u16,
        us_per_sample: u32,
    },
}

#[derive(Debug, Clone)]
pub struct CaptureConfig {
    pub probe_multiplier: ProbeType,
    pub mode: CaptureMode,
}

pub enum Notification {
    Success(String),
    Error(String),
}

#[derive(Debug)]
pub enum ControlCommand {
    Calibrate0V(ProbeType),
    Calibrate3V(ProbeType),
    StoreCalibration(),
    Pause,
    Resume,
}

#[derive(Debug, Clone)]
pub struct DataPoint {
    pub analog_channel: f64,
    pub digital_channels: [bool; 9],
}

/// Latest triggered capture. Written only by the triggered-capture parse task.
#[derive(Debug, Clone)]
pub struct DeviceData {
    pub x_values: Vec<f64>,
    pub data_points: Vec<DataPoint>,
    pub last_update: Instant,
}

/// Worker state as seen by the UI. Published only by the worker loop.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorkerStatus {
    pub running: bool,
    pub connected: bool,
    pub update_rate: f64,
    /// When the worker last read data from the device. The AGE of a stream, whose
    /// batches never reach [`DeviceData`].
    pub last_read: Instant,
}

fn mean(data: &[f64]) -> Option<f64> {
    let sum = data.iter().sum::<f64>();
    let count = data.len();

    match count {
        positive if positive > 0 => Some(sum / count as f64),
        _ => None,
    }
}

fn std_deviation(data: &[f64]) -> Option<f64> {
    match (mean(data), data.len()) {
        (Some(data_mean), count) if count > 0 => {
            let variance = data
                .iter()
                .map(|value| {
                    let diff = data_mean - *value;

                    diff * diff
                })
                .sum::<f64>()
                / count as f64;

            Some(variance.sqrt())
        }
        _ => None,
    }
}

impl DeviceData {
    pub fn get_analog_data(&self) -> (Vec<f64>, Vec<f64>) {
        let x = self.x_values.clone();
        let y: Vec<f64> = self.data_points.iter().map(|p| p.analog_channel).collect();
        let rmse = std_deviation(y.as_slice());
        tracing::debug!("RMS Error in window: {:?}", rmse);
        (x, y)
    }

    pub fn get_digital_channel_data(&self, channel: usize) -> (Vec<f64>, Vec<f64>) {
        if channel >= 9 {
            return (Vec::new(), Vec::new());
        }

        let x = self.x_values.clone();
        let y = self
            .data_points
            .iter()
            .map(|p| {
                if p.digital_channels[channel] {
                    1.0
                } else {
                    0.0
                }
            })
            .collect();
        (x, y)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TriggerSource {
    Analog,
    Digital,
}

#[derive(Debug, Clone)]
pub struct TriggerConfig {
    pub source: TriggerSource,
    pub analog: AnalogTriggerBuilder,
    pub digital: DigitalTrigger,
}

impl Default for TriggerConfig {
    fn default() -> Self {
        Self {
            source: TriggerSource::Digital,
            analog: AnalogTrigger::start_capturing_when(0.0).auto(),
            digital: DigitalTrigger::start_capturing_when().is_matching(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TriggeredCaptureConfig {
    pub time_frame: f64,
    pub trigger_config: TriggerConfig,
}

impl Default for TriggeredCaptureConfig {
    fn default() -> Self {
        Self {
            time_frame: 0.1,
            trigger_config: TriggerConfig::default(),
        }
    }
}

pub fn cycle_bitstate(state: BitState) -> BitState {
    match state {
        BitState::DontCare => BitState::High,
        BitState::High => BitState::Low,
        BitState::Low => BitState::DontCare,
    }
}

pub fn waveform_to_icon(waveform: Waveform) -> &'static str {
    match waveform {
        Waveform::Sine => "～",
        Waveform::Square => "⊓",
        Waveform::Triangle => "△",
        Waveform::Ekg => "💓",
    }
}

#[derive(Debug, Clone)]
pub struct WaveformConfig {
    pub enabled: bool,
    pub waveform_type: Waveform,
    pub frequency_hz: i32, // 10 Hz to 4000 Hz
}

impl Default for WaveformConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            waveform_type: Waveform::Sine,
            frequency_hz: 100, // Default 100 Hz
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::worker_interface::tests::device_in;

    /// Removing a device is what stops its worker: the worker's config receiver must
    /// see its sender closed, while other devices and their channels stay untouched.
    #[test]
    fn remove_device_drops_only_that_device() {
        let (first, first_rx) = device_in(CaptureMode::Continuous);
        let (second, second_rx) = device_in(CaptureMode::Continuous);
        let mut manager = DeviceManager {
            devices: vec![first, second],
        };

        manager.remove_device(2);
        assert_eq!(manager.get_devices().len(), 2);

        manager.remove_device(0);
        assert_eq!(manager.get_devices().len(), 1);
        assert!(
            first_rx.has_changed().is_err(),
            "removed worker must see its channel closed"
        );
        assert!(
            second_rx.has_changed().is_ok(),
            "remaining worker must keep its channel"
        );

        manager.remove_device(0);
        assert!(manager.get_devices().is_empty());
        assert!(second_rx.has_changed().is_err());
    }
}

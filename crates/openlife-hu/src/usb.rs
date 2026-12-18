//! USB host for Android phones (AOA), OpenLife gadgets, and composite accessories.
mod aoa;
mod bulk;
mod discovery;
mod reconnect;

pub use aoa::{AoaIdentity, EXIT_FRAME};
pub use bulk::aoa_transport;
pub use reconnect::{connect_with_retry, ReconnectPolicy};

use anyhow::{ensure, Context, Result};
use aoa::AoaControl;
use discovery::{InterfaceCandidate, UsbDeviceCandidate, UsbFilter};
use openlife_proto::transport::Transport;
use rusb::{DeviceHandle, GlobalContext, TransferType};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

type Handle = DeviceHandle<GlobalContext>;
const CONTROL: Duration = Duration::from_secs(2);
const PROBE_CONTROL: Duration = Duration::from_millis(500);

/// Severity level for live USB discovery and AOA progress logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbLogLevel {
    Info,
    Success,
    Warn,
    Error,
}

/// Progress update emitted during USB bus scanning and AOA negotiation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbLog {
    pub level: UsbLogLevel,
    pub message: String,
}

/// Options for discovering and opening a USB CarLife accessory.
#[derive(Debug, Clone)]
pub struct UsbConfig {
    /// Optional USB serial number to disambiguate multiple devices.
    pub serial: Option<String>,
    /// Allow sending AOA control transfers to non-accessory devices.
    pub allow_aoa_switch: bool,
    /// Six AOA identity strings presented to the phone before switching.
    pub identity: AoaIdentity,
    /// Probe `AOA_GET_PROTOCOL (51)` during discovery when `allow_aoa_switch` is
    /// enabled without a serial, so non-Android USB devices (e.g. iPhones) are ignored.
    pub probe_aoa_protocol: bool,
    /// Reset an already-enumerated AOA device before handshaking when
    /// `allow_aoa_switch` is enabled so Android exits stale AOA sessions cleanly.
    pub reset_stale_accessory: bool,
    /// Send the 8-byte AOA exit frame (`0xFFFF_FFFF`, length `0`) on disconnect.
    pub exit_on_close: bool,
    /// Issue a USB port reset on close (implied when `allow_aoa_switch` is enabled).
    pub reset_on_close: bool,
    /// Delay after AOA re-enumeration for Android to launch CarLife and open `/dev/usb_accessory`.
    pub post_switch_delay: Duration,
    /// Timeout waiting for the device to re-enumerate as `18d1:2d00`..=`2d05`.
    pub aoa_timeout: Duration,
    /// Elapsed time after AOA switch before accepting a single accessory whose
    /// serial changed or disappeared during re-enumeration.
    pub serial_fallback_after: Duration,
    /// Timeout waiting to claim the `ff/ff/00` bulk interface.
    pub claim_timeout: Duration,
    /// Timeout draining stale bytes from a reused accessory gadget.
    pub drain_timeout: Duration,
    /// Optional channel receiving human-readable USB AOA negotiation logs.
    pub log: Option<mpsc::UnboundedSender<UsbLog>>,
    /// Optional cooperative cancellation flag polled during discovery/AOA waits.
    pub cancel: Option<Arc<AtomicBool>>,
}

impl UsbConfig {
    pub fn from_serial(serial: Option<&str>) -> Self {
        Self {
            serial: serial.map(str::to_owned),
            allow_aoa_switch: serial.is_some(),
            ..Default::default()
        }
    }
}

impl Default for UsbConfig {
    fn default() -> Self {
        Self {
            serial: None,
            allow_aoa_switch: false,
            identity: AoaIdentity::default(),
            probe_aoa_protocol: true,
            reset_stale_accessory: true,
            exit_on_close: true,
            reset_on_close: false,
            post_switch_delay: Duration::from_millis(1500),
            aoa_timeout: Duration::from_secs(12),
            serial_fallback_after: Duration::from_secs(4),
            claim_timeout: Duration::from_millis(1200),
            drain_timeout: CONTROL,
            log: None,
            cancel: None,
        }
    }
}

fn emit_log(
    sink: Option<&mpsc::UnboundedSender<UsbLog>>,
    level: UsbLogLevel,
    message: impl Into<String>,
) {
    let message = message.into();
    match level {
        UsbLogLevel::Error => tracing::warn!("{message}"),
        UsbLogLevel::Warn | UsbLogLevel::Success | UsbLogLevel::Info => tracing::info!("{message}"),
    }
    if let Some(tx) = sink {
        let _ = tx.send(UsbLog { level, message });
    }
}

/// Open a unique accessory. Supplying a serial also permits an AOA switch on
/// the matching phone or `1d6b:0104` box.
pub async fn connect(serial: Option<&str>) -> Result<impl Transport> {
    connect_with(UsbConfig::from_serial(serial)).await
}

/// Open a USB CarLife accessory using explicit discovery and AOA settings.
pub async fn connect_with(config: UsbConfig) -> Result<impl Transport> {
    let (handle, interface, input, output, exit_on_close, reset_on_close) =
        tokio::task::spawn_blocking(move || open(&config)).await??;
    Ok(bulk::transport(
        handle,
        interface,
        input,
        output,
        exit_on_close,
        reset_on_close,
    ))
}

fn ensure_not_cancelled(config: &UsbConfig) -> Result<()> {
    ensure!(
        !config
            .cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire)),
        "USB connection cancelled"
    );
    Ok(())
}

fn sleep_cancellable(config: &UsbConfig, duration: Duration) -> Result<()> {
    let deadline = Instant::now() + duration;
    loop {
        ensure_not_cancelled(config)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

struct RusbAoa<'a>(&'a Handle);

impl RusbAoa<'_> {
    fn get_protocol_with_timeout(&self, timeout: Duration) -> Result<u16> {
        let mut version = [0; 2];
        let n = self
            .0
            .read_control(0xc0, 51, 0, 0, &mut version, timeout)
            .context("AOA GET_PROTOCOL")?;
        ensure!(n == 2, "short AOA GET_PROTOCOL response");
        Ok(u16::from_le_bytes(version))
    }
}

impl AoaControl for RusbAoa<'_> {
    fn get_protocol(&self) -> Result<u16> {
        self.get_protocol_with_timeout(CONTROL)
    }

    fn send_string(&self, index: u16, value: &str) -> Result<()> {
        let payload = format!("{value}\0");
        let n = self
            .0
            .write_control(0x40, 52, 0, index, payload.as_bytes(), CONTROL)
            .with_context(|| format!("AOA SEND_STRING {index}"))?;
        ensure!(n == payload.len(), "short AOA string write at {index}");
        Ok(())
    }

    fn start_accessory(&self) -> Result<()> {
        self.0
            .write_control(0x40, 53, 0, 0, &[], CONTROL)
            .context("AOA START")?;
        Ok(())
    }
}

struct ScannedDevice {
    info: UsbDeviceCandidate,
    handle: Handle,
    aoa_version: Option<u16>,
}

fn scan_candidates(allow_switch: bool, probe_aoa: bool) -> Result<(Vec<ScannedDevice>, usize)> {
    let mut out = Vec::new();
    let mut busy_accessory: Option<anyhow::Error> = None;
    let devices = rusb::devices()?;
    let total_devices = devices.len();
    for device in devices.iter() {
        let desc = match device.device_descriptor() {
            Ok(d) => d,
            Err(e) => {
                tracing::debug!("skipping USB device with unreadable descriptor: {e}");
                continue;
            }
        };
        if !aoa::is_candidate(
            desc.vendor_id(),
            desc.product_id(),
            desc.class_code(),
            allow_switch,
        ) {
            continue;
        }
        let is_aoa = aoa::is_accessory(desc.vendor_id(), desc.product_id());
        let interface_classes: Vec<u8> = device
            .active_config_descriptor()
            .or_else(|_| device.config_descriptor(0))
            .map(|cfg| {
                cfg.interfaces()
                    .flat_map(|iface| iface.descriptors().map(|alt| alt.class_code()))
                    .collect()
            })
            .unwrap_or_default();
        if !is_aoa && discovery::is_peripheral_interface_classes(&interface_classes) {
            continue;
        }
        let handle = match device.open() {
            Ok(h) => h,
            Err(e @ (rusb::Error::Access | rusb::Error::NotSupported))
                if is_aoa || allow_switch =>
            {
                if busy_accessory.is_none() {
                    busy_accessory = Some(anyhow::Error::new(e).context(format!(
                        "USB device {:04x}:{:04x} is busy or inaccessible (close adb or other holders)",
                        desc.vendor_id(),
                        desc.product_id()
                    )));
                }
                continue;
            }
            Err(e @ (rusb::Error::Access | rusb::Error::NotSupported | rusb::Error::NoDevice)) => {
                tracing::debug!(
                    "skipping unopenable USB {:04x}:{:04x}: {e}",
                    desc.vendor_id(),
                    desc.product_id()
                );
                continue;
            }
            Err(e) => return Err(e).context("open USB device"),
        };
        let mut probed_version = None;
        let aoa_supported = if !is_aoa && probe_aoa {
            match RusbAoa(&handle).get_protocol_with_timeout(PROBE_CONTROL) {
                Ok(v) => {
                    probed_version = (v >= 1).then_some(v);
                    let supported = v >= 1;
                    if !supported {
                        tracing::debug!(
                            "skipping non-AOA USB device {:04x}:{:04x} (version={v})",
                            desc.vendor_id(),
                            desc.product_id()
                        );
                    }
                    Some(supported)
                }
                Err(e)
                    if matches!(
                        e.downcast_ref::<rusb::Error>(),
                        Some(rusb::Error::Access | rusb::Error::Busy)
                    ) =>
                {
                    if busy_accessory.is_none() {
                        busy_accessory = Some(e.context(format!(
                            "USB device {:04x}:{:04x} is busy during AOA probe (close adb or other holders)",
                            desc.vendor_id(),
                            desc.product_id()
                        )));
                    }
                    continue;
                }
                Err(e) => {
                    tracing::debug!(
                        "skipping non-AOA USB device {:04x}:{:04x}: {e}",
                        desc.vendor_id(),
                        desc.product_id()
                    );
                    Some(false)
                }
            }
        } else {
            None
        };
        let serial = if desc.serial_number_string_index().is_some() {
            handle
                .read_languages(CONTROL)
                .ok()
                .and_then(|langs| langs.first().copied())
                .and_then(|lang| handle.read_serial_number_string(lang, &desc, CONTROL).ok())
        } else {
            None
        };
        out.push(ScannedDevice {
            info: UsbDeviceCandidate {
                vid: desc.vendor_id(),
                pid: desc.product_id(),
                device_class: desc.class_code(),
                bus: device.bus_number(),
                address: device.address(),
                serial,
                interface_classes,
                aoa_supported,
            },
            handle,
            aoa_version: probed_version,
        });
    }
    if out.is_empty() {
        if let Some(err) = busy_accessory {
            return Err(err);
        }
    }
    Ok((out, total_devices))
}

fn select_scanned(config: &UsbConfig) -> Result<(ScannedDevice, bool, usize)> {
    let filter = UsbFilter {
        serial: config.serial.clone(),
        allow_aoa_switch: config.allow_aoa_switch,
    };
    let probe_aoa = config.allow_aoa_switch && config.probe_aoa_protocol && config.serial.is_none();
    let (scanned, total_devices) = scan_candidates(config.allow_aoa_switch, probe_aoa)?;
    let infos: Vec<UsbDeviceCandidate> = scanned.iter().map(|s| s.info.clone()).collect();
    let selection = discovery::select_device(&infos, &filter)?;
    let chosen = scanned
        .into_iter()
        .nth(selection.index)
        .context("selected USB device missing")?;
    Ok((chosen, selection.needs_aoa_switch, total_devices))
}

fn wait_for_reenumerated_descriptor(config: &UsbConfig, deadline: Instant) -> Result<(u16, u16)> {
    loop {
        ensure_not_cancelled(config)?;
        for device in rusb::devices()?.iter() {
            if let Ok(desc) = device.device_descriptor() {
                if aoa::is_accessory(desc.vendor_id(), desc.product_id()) {
                    return Ok((desc.vendor_id(), desc.product_id()));
                }
            }
        }
        ensure!(
            Instant::now() < deadline,
            "AOA requested but matching USB accessory did not appear"
        );
        sleep_cancellable(config, Duration::from_millis(100))?;
    }
}

fn wait_for_reenumerated_accessory(
    config: &UsbConfig,
    start: Instant,
    deadline: Instant,
    allow_fallback_immediately: bool,
) -> Result<ScannedDevice> {
    loop {
        ensure_not_cancelled(config)?;
        let (re_scanned, _) = scan_candidates(false, false)?;
        let re_infos: Vec<UsbDeviceCandidate> = re_scanned.iter().map(|s| s.info.clone()).collect();
        let allow_fallback =
            allow_fallback_immediately || start.elapsed() >= config.serial_fallback_after;
        if let Some(idx) = discovery::match_reenumerated_accessory(
            &re_infos,
            config.serial.as_deref(),
            allow_fallback,
        )? {
            return re_scanned
                .into_iter()
                .nth(idx)
                .context("reenumerated USB accessory missing");
        }
        ensure!(
            Instant::now() < deadline,
            "AOA requested but matching USB accessory did not appear"
        );
        sleep_cancellable(config, Duration::from_millis(150))?;
    }
}

fn open(config: &UsbConfig) -> Result<(Handle, u8, u8, u8, bool, bool)> {
    ensure_not_cancelled(config)?;
    let log = config.log.as_ref();
    emit_log(
        log,
        UsbLogLevel::Info,
        if config.allow_aoa_switch {
            "正在启动 USB AOA 模式，扫描 USB 总线与 Android 设备..."
        } else {
            "正在扫描已就绪的 USB CarLife 配件..."
        },
    );
    let (mut chosen, mut needs_switch, total_devices) = select_scanned(config)?;
    emit_log(
        log,
        UsbLogLevel::Info,
        format!("正在扫描 USB 总线，共检测到 {total_devices} 个 USB 设备"),
    );

    if !needs_switch && config.allow_aoa_switch && config.reset_stale_accessory {
        emit_log(
            log,
            UsbLogLevel::Warn,
            format!(
                "检测到设备处于残留 AOA 模式 (VID=0x{:04x} PID=0x{:04x})，正在触发复位重拉起...",
                chosen.info.vid, chosen.info.pid
            ),
        );
        if let Err(err) = chosen.handle.reset() {
            tracing::debug!("stale AOA USB reset failed: {err}");
        }
        drop(chosen);
        sleep_cancellable(config, config.post_switch_delay)?;
        (chosen, needs_switch, _) = select_scanned(config)?;
    }

    let handle = if needs_switch {
        let ver_note = chosen
            .aoa_version
            .map(|v| format!(" AOA_Version={v}"))
            .unwrap_or_default();
        emit_log(
            log,
            UsbLogLevel::Success,
            format!(
                "发现支持 AOA 协议的 Android 设备 (VID=0x{:04x} PID=0x{:04x}{ver_note})",
                chosen.info.vid, chosen.info.pid
            ),
        );
        emit_log(
            log,
            UsbLogLevel::Info,
            format!(
                "正在发送 52/53 号指令 ({} / {})，触发手机端拉起 CarLife...",
                config.identity.manufacturer, config.identity.model
            ),
        );
        aoa::request_accessory_with(&RusbAoa(&chosen.handle), &config.identity)?;
        drop(chosen);
        emit_log(
            log,
            UsbLogLevel::Info,
            format!(
                "等待 Android 手机 USB 重枚举 (最长 {} 秒)...",
                config.aoa_timeout.as_secs()
            ),
        );
        let start = Instant::now();
        let deadline = start + config.aoa_timeout;
        sleep_cancellable(config, Duration::from_millis(150))?;
        let (vid, pid) = wait_for_reenumerated_descriptor(config, deadline)?;
        emit_log(
            log,
            UsbLogLevel::Success,
            format!("手机已切换至 AOA 配件模式！(VID=0x{vid:04x} PID=0x{pid:04x})"),
        );
        if !config.post_switch_delay.is_zero() {
            sleep_cancellable(config, config.post_switch_delay)?;
        }
        // Open only once after post_switch_delay so transient macOS re-enumeration settles first.
        wait_for_reenumerated_accessory(
            config,
            start,
            Instant::now() + config.aoa_timeout.max(Duration::from_secs(3)),
            true,
        )?
        .handle
    } else {
        emit_log(
            log,
            UsbLogLevel::Success,
            format!(
                "检测到已处于 AOA 配件模式的设备 (VID=0x{:04x} PID=0x{:04x})",
                chosen.info.vid, chosen.info.pid
            ),
        );
        chosen.handle
    };

    let _ = handle.set_auto_detach_kernel_driver(true);
    let usb_config = handle
        .device()
        .active_config_descriptor()
        .or_else(|_| handle.device().config_descriptor(0))?;
    if handle.active_configuration().ok() != Some(usb_config.number()) {
        if let Err(err) = handle.set_active_configuration(usb_config.number()) {
            tracing::debug!(
                "USB set_active_configuration({}) failed: {err}",
                usb_config.number()
            );
        }
    }
    let mut interfaces = Vec::new();
    for interface in usb_config.interfaces() {
        for alt in interface.descriptors() {
            let bulk_endpoints = alt
                .endpoint_descriptors()
                .filter(|ep| ep.transfer_type() == TransferType::Bulk)
                .map(|ep| ep.address())
                .collect();
            interfaces.push(InterfaceCandidate {
                interface_number: alt.interface_number(),
                alternate_setting: alt.setting_number(),
                class_code: alt.class_code(),
                sub_class_code: alt.sub_class_code(),
                protocol_code: alt.protocol_code(),
                bulk_endpoints,
            });
        }
    }
    let selected = discovery::select_accessory_interface(&interfaces)?;

    let deadline = Instant::now() + config.claim_timeout;
    loop {
        ensure_not_cancelled(config)?;
        match handle.claim_interface(selected.interface_number) {
            Ok(()) => break,
            Err(e @ rusb::Error::Busy) if Instant::now() < deadline => {
                tracing::debug!(
                    "waiting for previous USB interface {} to close: {e}",
                    selected.interface_number
                );
                sleep_cancellable(config, Duration::from_millis(50))?;
            }
            Err(e) => return Err(e).context("claim USB accessory interface"),
        }
    }
    if selected.alternate_setting != 0 {
        handle.set_alternate_setting(selected.interface_number, selected.alternate_setting)?;
    }
    if !needs_switch {
        // A prior host can exit mid-frame while an accessory or composite gadget stays up.
        let mut buf = vec![0; 65536];
        let deadline = Instant::now() + config.drain_timeout;
        loop {
            ensure_not_cancelled(config)?;
            match handle.read_bulk(selected.input_endpoint, &mut buf, Duration::from_millis(40)) {
                Ok(n) => tracing::debug!("discarded {n} stale USB bytes before VERSION"),
                Err(e @ rusb::Error::Timeout) => {
                    tracing::trace!("USB input idle before VERSION: {e}");
                    break;
                }
                Err(e) => return Err(e).context("drain previous USB session"),
            }
            ensure!(
                Instant::now() < deadline,
                "previous USB session still streaming"
            );
        }
    }
    emit_log(
        log,
        UsbLogLevel::Success,
        format!(
            "成功捕获 AOA 端点 (Bulk IN=0x{:02x}, Bulk OUT=0x{:02x})，启动协议握手状态机...",
            selected.input_endpoint, selected.output_endpoint
        ),
    );
    Ok((
        handle,
        selected.interface_number,
        selected.input_endpoint,
        selected.output_endpoint,
        config.exit_on_close,
        config.reset_on_close || config.allow_aoa_switch,
    ))
}

#[cfg(test)]
#[path = "../tests/usb/selection.rs"]
mod tests;

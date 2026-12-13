//! USB host for an OpenLife gadget or a composite accessory with ADB.
mod bulk;
use anyhow::{bail, ensure, Context, Result};
use openlife_proto::transport::Transport;
use rusb::{DeviceHandle, GlobalContext, TransferType};
use std::time::{Duration, Instant};

type Handle = DeviceHandle<GlobalContext>;
const CONTROL: Duration = Duration::from_secs(2);

/// Open a unique accessory. Supplying a serial also permits an AOA switch on
/// the matching 1d6b:0104 box. This temporarily disconnects its ADB interface.
pub async fn connect(serial: Option<&str>) -> Result<impl Transport> {
    let serial = serial.map(str::to_owned);
    let (handle, input, output) =
        tokio::task::spawn_blocking(move || open(serial.as_deref())).await??;
    Ok(bulk::transport(handle, input, output))
}

fn candidate(vid: u16, pid: u16, allow_switch: bool) -> bool {
    matches!((vid, pid), (0x18d1, 0x2d00 | 0x2d01))
        || allow_switch && (vid, pid) == (0x1d6b, 0x0104)
}

fn find(serial: Option<&str>, allow_switch: bool) -> Result<Option<(Handle, bool)>> {
    let mut selected = None;
    for device in rusb::devices()?.iter() {
        let desc = device.device_descriptor()?;
        if !candidate(desc.vendor_id(), desc.product_id(), allow_switch) {
            continue;
        }
        let handle = device.open().context("open USB device")?;
        if let Some(expected) = serial {
            if desc.serial_number_string_index().is_none() {
                continue;
            }
            let language = *handle
                .read_languages(CONTROL)?
                .first()
                .context("USB device has no descriptor language")?;
            if handle.read_serial_number_string(language, &desc, CONTROL)? != expected {
                continue;
            }
        }
        ensure!(
            selected.is_none(),
            "multiple USB devices match, specify a unique serial"
        );
        selected = Some((handle, desc.vendor_id() == 0x1d6b));
    }
    Ok(selected)
}

fn open(serial: Option<&str>) -> Result<(Handle, u8, u8)> {
    let (mut handle, baseline) = find(serial, serial.is_some())?
        .context("no matching USB accessory (use --usb SERIAL for a box in ADB mode)")?;
    if baseline {
        request_accessory(&handle)?;
        drop(handle);
        let deadline = Instant::now() + Duration::from_secs(12);
        handle = loop {
            std::thread::sleep(Duration::from_millis(150));
            if let Some((device, _)) = find(serial, false)? {
                break device;
            }
            ensure!(
                Instant::now() < deadline,
                "AOA requested but matching USB accessory did not appear"
            );
        };
    }
    let config = handle.device().active_config_descriptor()?;
    let mut selected = None;
    for interface in config.interfaces() {
        for alt in interface.descriptors() {
            if (alt.class_code(), alt.sub_class_code(), alt.protocol_code()) != (0xff, 0xff, 0) {
                continue;
            }
            ensure!(selected.is_none(), "ambiguous accessory interfaces");
            let endpoints = alt
                .endpoint_descriptors()
                .filter(|ep| ep.transfer_type() == TransferType::Bulk)
                .map(|ep| ep.address());
            let (input, output) = pair(endpoints)?;
            selected = Some((alt.interface_number(), alt.setting_number(), input, output));
        }
    }
    let (number, setting, input, output) =
        selected.context("missing ff/ff/00 accessory interface")?;
    let deadline = Instant::now() + Duration::from_millis(1200);
    loop {
        match handle.claim_interface(number) {
            Ok(()) => break,
            Err(e @ rusb::Error::Busy) if Instant::now() < deadline => {
                tracing::debug!("waiting for previous USB interface {number} to close: {e}");
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e).context("claim USB accessory interface"),
        }
    }
    if setting != 0 {
        handle.set_alternate_setting(number, setting)?;
    }
    if !baseline && handle.device().device_descriptor()?.product_id() == 0x2d01 {
        // A prior host can exit mid-frame while the composite gadget stays up.
        let mut buf = vec![0; 65536];
        let deadline = Instant::now() + CONTROL;
        loop {
            match handle.read_bulk(input, &mut buf, Duration::from_millis(40)) {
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
    Ok((handle, input, output))
}

fn pair(endpoints: impl Iterator<Item = u8>) -> Result<(u8, u8)> {
    let (mut input, mut output) = (None, None);
    for ep in endpoints {
        let slot = if ep & 0x80 != 0 {
            &mut input
        } else {
            &mut output
        };
        ensure!(slot.replace(ep).is_none(), "ambiguous USB bulk endpoints");
    }
    match (input, output) {
        (Some(i), Some(o)) => Ok((i, o)),
        _ => bail!("missing USB bulk IN or OUT"),
    }
}

fn request_accessory(handle: &Handle) -> Result<()> {
    let mut version = [0; 2];
    let n = handle
        .read_control(0xc0, 51, 0, 0, &mut version, CONTROL)
        .context("AOA GET_PROTOCOL")?;
    ensure!(
        n == 2 && u16::from_le_bytes(version) > 0,
        "invalid AOA version"
    );
    let strings = [
        "OpenLife",
        "CarLife",
        "CarLife HU",
        "2.0",
        "https://carlife.baidu.com",
        "OpenLife-HU",
    ];
    for (index, value) in strings.iter().enumerate() {
        let payload = format!("{value}\0");
        let n = handle
            .write_control(0x40, 52, 0, index as u16, payload.as_bytes(), CONTROL)
            .with_context(|| format!("AOA SEND_STRING {index}"))?;
        ensure!(n == payload.len(), "short AOA string write at {index}");
    }
    handle
        .write_control(0x40, 53, 0, 0, &[], CONTROL)
        .context("AOA START")?;
    Ok(())
}

#[cfg(test)]
#[path = "../tests/usb/selection.rs"]
mod tests;

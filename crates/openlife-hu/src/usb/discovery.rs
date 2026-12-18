use super::aoa::{is_accessory, is_candidate};
use anyhow::{bail, ensure, Context, Result};

/// Hardware-independent descriptor snapshot used for device selection and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbDeviceCandidate {
    pub vid: u16,
    pub pid: u16,
    pub device_class: u8,
    pub bus: u8,
    pub address: u8,
    pub serial: Option<String>,
    pub interface_classes: Vec<u8>,
    /// `Some(true/false)` when `AOA_GET_PROTOCOL` was probed during discovery; `None` if unprobed.
    pub aoa_supported: Option<bool>,
}

pub(super) fn is_peripheral_interface_classes(classes: &[u8]) -> bool {
    !classes.is_empty()
        && classes.iter().all(|c| {
            matches!(
                c,
                0x01 | 0x02 | 0x03 | 0x07 | 0x08 | 0x09 | 0x0a | 0x0e | 0xe0
            )
        })
}

fn is_peripheral_only(device: &UsbDeviceCandidate) -> bool {
    is_peripheral_interface_classes(&device.interface_classes)
}

fn describe_candidates(devices: &[UsbDeviceCandidate], indices: &[usize]) -> String {
    indices
        .iter()
        .map(|&i| {
            let d = &devices[i];
            match d.serial.as_deref() {
                Some(s) => format!("{:04x}:{:04x} (serial={s})", d.vid, d.pid),
                None => format!(
                    "{:04x}:{:04x} (bus={} addr={})",
                    d.vid, d.pid, d.bus, d.address
                ),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Filter controlling which USB device may be selected and switched to AOA.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsbFilter {
    pub serial: Option<String>,
    pub allow_aoa_switch: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceMatch {
    pub index: usize,
    pub needs_aoa_switch: bool,
}

/// Select a unique USB device matching `filter`.
///
/// Already-enumerated AOA accessories (`18d1:2d00`..=`2d05`) are preferred over
/// non-accessory devices when both are present without a serial filter.
pub fn select_device(devices: &[UsbDeviceCandidate], filter: &UsbFilter) -> Result<DeviceMatch> {
    let mut accessory_matches = Vec::new();
    let mut switch_matches = Vec::new();

    for (index, dev) in devices.iter().enumerate() {
        if !is_candidate(dev.vid, dev.pid, dev.device_class, filter.allow_aoa_switch) {
            continue;
        }
        if let Some(expected) = filter.serial.as_deref() {
            if dev.serial.as_deref() != Some(expected) {
                continue;
            }
        } else if !is_accessory(dev.vid, dev.pid)
            && (is_peripheral_only(dev) || dev.aoa_supported == Some(false))
        {
            continue;
        }
        if is_accessory(dev.vid, dev.pid) {
            accessory_matches.push(index);
        } else {
            switch_matches.push(index);
        }
    }

    let chosen = if !accessory_matches.is_empty() {
        ensure!(
            accessory_matches.len() == 1,
            "multiple USB accessories match ({}), specify a unique serial",
            describe_candidates(devices, &accessory_matches)
        );
        DeviceMatch {
            index: accessory_matches[0],
            needs_aoa_switch: false,
        }
    } else if !switch_matches.is_empty() {
        ensure!(
            switch_matches.len() == 1,
            "multiple USB devices match for AOA switch ({}), specify a unique serial",
            describe_candidates(devices, &switch_matches)
        );
        DeviceMatch {
            index: switch_matches[0],
            needs_aoa_switch: true,
        }
    } else {
        bail!("no matching USB accessory (specify a serial or enable AOA switch)");
    };

    Ok(chosen)
}

/// Match a re-enumerated AOA accessory after `AOA START`.
///
/// If `expected_serial` is given, an exact serial match is preferred. If
/// `allow_serial_fallback` is true and no exact match exists yet, a unique
/// `18d1:2d00/2d01` accessory is accepted (some phones drop or alter their
/// serial string after entering AOA mode).
pub fn match_reenumerated_accessory(
    devices: &[UsbDeviceCandidate],
    expected_serial: Option<&str>,
    allow_serial_fallback: bool,
) -> Result<Option<usize>> {
    let accessories: Vec<(usize, &UsbDeviceCandidate)> = devices
        .iter()
        .enumerate()
        .filter(|(_, d)| is_accessory(d.vid, d.pid))
        .collect();

    if let Some(serial) = expected_serial {
        let exact: Vec<usize> = accessories
            .iter()
            .filter(|(_, d)| d.serial.as_deref() == Some(serial))
            .map(|(i, _)| *i)
            .collect();
        if !exact.is_empty() {
            ensure!(
                exact.len() == 1,
                "multiple re-enumerated USB accessories match serial {serial}"
            );
            return Ok(Some(exact[0]));
        }
        if allow_serial_fallback && accessories.len() == 1 {
            return Ok(Some(accessories[0].0));
        }
        return Ok(None);
    }

    if accessories.is_empty() {
        return Ok(None);
    }
    ensure!(
        accessories.len() == 1,
        "multiple USB accessories appeared after AOA switch, specify a unique serial"
    );
    Ok(Some(accessories[0].0))
}

/// Hardware-independent interface descriptor snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceCandidate {
    pub interface_number: u8,
    pub alternate_setting: u8,
    pub class_code: u8,
    pub sub_class_code: u8,
    pub protocol_code: u8,
    pub bulk_endpoints: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectedInterface {
    pub interface_number: u8,
    pub alternate_setting: u8,
    pub input_endpoint: u8,
    pub output_endpoint: u8,
}

/// Select the unique `ff/ff/00` AOA interface and its bulk IN/OUT endpoints.
pub fn select_accessory_interface(interfaces: &[InterfaceCandidate]) -> Result<SelectedInterface> {
    let mut selected = None;
    for alt in interfaces {
        if (alt.class_code, alt.sub_class_code, alt.protocol_code) != (0xff, 0xff, 0) {
            continue;
        }
        ensure!(selected.is_none(), "ambiguous accessory interfaces");
        let (input_endpoint, output_endpoint) = pair(alt.bulk_endpoints.iter().copied())?;
        selected = Some(SelectedInterface {
            interface_number: alt.interface_number,
            alternate_setting: alt.alternate_setting,
            input_endpoint,
            output_endpoint,
        });
    }
    selected.context("missing ff/ff/00 accessory interface")
}

/// Split bulk endpoint addresses into `(IN, OUT)`.
pub fn pair(endpoints: impl Iterator<Item = u8>) -> Result<(u8, u8)> {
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

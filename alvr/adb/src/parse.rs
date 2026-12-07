// https://cs.android.com/android/platform/superproject/main/+/7dbe542b9a93fb3cee6c528e16e2d02a26da7cc0:packages/modules/adb/transport.cpp;l=1409
// The serial number is printed with a "%-22s" format, meaning that it's a left-aligned space-padded string of 22 characters.
const SERIAL_NUMBER_COLUMN_LENGTH: usize = 22;

// https://cs.android.com/android/platform/superproject/main/+/7dbe542b9a93fb3cee6c528e16e2d02a26da7cc0:packages/modules/adb/adb.h;l=104-122
#[derive(Debug)]
pub enum ConnectionState {
    Authorizing,
    Bootloader,
    Connecting,
    Detached,
    Device,
    Host,
    NoPermissions, // https://cs.android.com/android/platform/superproject/main/+/main:system/core/diagnose_usb/diagnose_usb.cpp;l=83-90
    Offline,
    Recovery,
    Rescue,
    Sideload,
    Unauthorized,
}

pub fn parse_connection_state(value: &str) -> Option<ConnectionState> {
    match value {
        "authorizing" => Some(ConnectionState::Authorizing),
        "bootloader" => Some(ConnectionState::Bootloader),
        "connecting" => Some(ConnectionState::Connecting),
        "detached" => Some(ConnectionState::Detached),
        "device" => Some(ConnectionState::Device),
        "host" => Some(ConnectionState::Host),
        "offline" => Some(ConnectionState::Offline),
        "recovery" => Some(ConnectionState::Recovery),
        "rescue" => Some(ConnectionState::Rescue),
        "sideload" => Some(ConnectionState::Sideload),
        "unauthorized" => Some(ConnectionState::Unauthorized),
        _ => None,
    }
}

fn parse_pair(pair: &str) -> Option<String> {
    let mut slice = pair.split(':');
    let _key = slice.next();

    slice.next().map(|value| value.to_string())
}

// https://cs.android.com/android/platform/superproject/main/+/7dbe542b9a93fb3cee6c528e16e2d02a26da7cc0:packages/modules/adb/adb.h;l=95-100
#[derive(Debug)]
pub enum TransportType {
    Usb,
    Local,
    Any,
    Host,
}

pub fn parse_transport_type(pair: &str) -> Option<TransportType> {
    let mut slice = pair.split(':');
    let _key = slice.next();

    if let Ok(value) = slice.next()?.parse::<u8>() {
        match value {
            0 => Some(TransportType::Usb),
            1 => Some(TransportType::Local),
            2 => Some(TransportType::Any),
            3 => Some(TransportType::Host),
            _ => None,
        }
    } else {
        None
    }
}

// https://cs.android.com/android/platform/superproject/main/+/7dbe542b9a93fb3cee6c528e16e2d02a26da7cc0:packages/modules/adb/transport.cpp;l=1398
#[derive(Debug)]
pub struct Device {
    pub connection_state: Option<ConnectionState>,
    pub device: Option<String>,
    pub model: Option<String>,
    pub product: Option<String>,
    pub serial: Option<String>,
    pub transport_type: Option<TransportType>,
}

pub fn parse_device(line: &str) -> Option<Device> {
    if line.len() < SERIAL_NUMBER_COLUMN_LENGTH {
        return None;
    }
    let (left, right) = line.split_at(SERIAL_NUMBER_COLUMN_LENGTH);
    let serial = (!left.contains("(no serial number)")).then(|| left.trim().to_owned());
    let mut remaining = right.trim();

    let connection_state = if remaining.starts_with("no permissions") {
        // Since the current user's name can be printed in the error message,
        // we are gambling that there's not a "]" in it.
        if let Some((_, right)) = remaining.split_once(']') {
            remaining = right;
            Some(ConnectionState::NoPermissions)
        } else {
            None
        }
    } else if let Some((left, right)) = remaining.split_once(' ') {
        remaining = right;
        parse_connection_state(left)
    } else {
        None
    };

    let mut slices = remaining.split_whitespace();
    let product = slices.next().and_then(parse_pair);
    let model = slices.next().and_then(parse_pair);
    let device = slices.next().and_then(parse_pair);
    let transport_type = slices.next().and_then(parse_transport_type);

    Some(Device {
        connection_state,
        device,
        model,
        product,
        serial,
        transport_type,
    })
}

#[derive(Debug)]
pub struct ForwardedPorts {
    pub local: u16,
    pub remote: u16,
    pub serial: String,
}

pub fn parse_forwarded_ports(line: &str) -> Option<ForwardedPorts> {
    let mut slices = line.split_whitespace();
    let serial = slices.next();
    let local = parse_port(slices.next()?);
    let remote = parse_port(slices.next()?);

    if let Some(serial) = serial
        && let Some(local) = local
        && let Some(remote) = remote
    {
        Some(ForwardedPorts {
            local,
            remote,
            serial: serial.to_owned(),
        })
    } else {
        None
    }
}

fn parse_port(value: &str) -> Option<u16> {
    let mut slices = value.split(':');
    let _protocol = slices.next();
    let maybe_port = slices.next();

    maybe_port.and_then(|p| p.parse::<u16>().ok())
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ControllerBattery {
    pub gauge_value: f32,
    pub is_plugged: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct QuestControllerBatteries {
    pub left: Option<ControllerBattery>,
    pub right: Option<ControllerBattery>,
}

/// Parses Meta Quest `dumpsys OVRRemoteService` output for paired left/right controller battery
/// levels. When multiple paired devices exist for the same hand, active/connected controllers take
/// precedence over disabled/disconnected ones.
pub fn parse_ovr_remote_service_batteries(output: &str) -> QuestControllerBatteries {
    let mut best_left: Option<(u8, ControllerBattery)> = None;
    let mut best_right: Option<(u8, ControllerBattery)> = None;

    for line in output.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with("Paired device:") {
            continue;
        }

        let mut hand: Option<bool> = None; // false = left, true = right
        let mut battery_pct: Option<u32> = None;
        let mut is_plugged = false;
        let mut priority: u8 = 0;

        for field in trimmed.split(',') {
            let Some((raw_key, raw_val)) = field.split_once(':') else {
                continue;
            };
            let key = raw_key.trim();
            let val = raw_val.trim();

            if key.eq_ignore_ascii_case("Type") {
                if val.eq_ignore_ascii_case("Left") {
                    hand = Some(false);
                } else if val.eq_ignore_ascii_case("Right") {
                    hand = Some(true);
                }
            } else if key.eq_ignore_ascii_case("Battery") {
                if let Some(pct_str) = val.strip_suffix('%')
                    && let Ok(pct) = pct_str.trim().parse::<u32>()
                {
                    battery_pct = Some(pct.min(100));
                }
            } else if key.eq_ignore_ascii_case("Status") {
                if val.eq_ignore_ascii_case("Active") {
                    priority = priority.max(2);
                }
            } else if key.eq_ignore_ascii_case("ExternalStatus") {
                let upper = val.to_ascii_uppercase();
                if upper.starts_with("CONNECTED") {
                    priority = priority.max(1);
                }
            } else if key.eq_ignore_ascii_case("Charging")
                || key.eq_ignore_ascii_case("isCharging")
            {
                is_plugged = matches!(val, "1")
                    || val.eq_ignore_ascii_case("true")
                    || val.eq_ignore_ascii_case("yes");
            }
        }

        let (Some(is_right), Some(pct)) = (hand, battery_pct) else {
            continue;
        };

        let sample = ControllerBattery {
            gauge_value: pct as f32 / 100.0,
            is_plugged,
        };
        let slot = if is_right {
            &mut best_right
        } else {
            &mut best_left
        };
        if slot.is_none_or(|(best_prio, _)| priority > best_prio) {
            *slot = Some((priority, sample));
        }
    }

    QuestControllerBatteries {
        left: best_left.map(|(_, b)| b),
        right: best_right.map(|(_, b)| b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quest2_ovr_remote_service_output() {
        let sample = r#"
  Paired device: 379b036cb3d85c36, Type:  Right, Model: JEDI, HardwareRev: 0x08, Firmware: 1.9.2, ImuModel: ICM42686, Battery: 80%, isAttached: 0, Serial Number: 1WMHCR10FD1045, Status: Active, ExternalStatus: CONNECTED_INACTIVE, TrackingStatus: NONE, BrightnessLevel: GOOD
      18:35:30.025 (188.064s ago) - from=Active exitingStream=0 battery=80 activeFor=0.004s
  Paired device: 2244aead29fbd222, Type:   Left, Model: JEDI, HardwareRev: 0x08, Firmware: 1.9.2, ImuModel: ICM42686, Battery: 65%, isAttached: 0, Serial Number: 1WMHCL30DQ2425, Status: Disabled, ExternalStatus: DISABLED, TrackingStatus: ORIENTATION, BrightnessLevel: GOOD
"#;
        let parsed = parse_ovr_remote_service_batteries(sample);
        assert_eq!(
            parsed.left,
            Some(ControllerBattery {
                gauge_value: 0.65,
                is_plugged: false,
            })
        );
        assert_eq!(
            parsed.right,
            Some(ControllerBattery {
                gauge_value: 0.80,
                is_plugged: false,
            })
        );
    }

    #[test]
    fn prefers_active_paired_controller_and_parses_charging() {
        let sample = r#"
  Paired device: aaa, Type: Left, Battery: 10%, Status: Disabled, ExternalStatus: DISABLED
  Paired device: bbb, Type: Left, Battery: 92%, Charging: true, Status: Active, ExternalStatus: CONNECTED
  Paired device: ccc, Type: Right, Battery: 100%, isCharging: 1, Status: Active
"#;
        let parsed = parse_ovr_remote_service_batteries(sample);
        assert_eq!(
            parsed.left,
            Some(ControllerBattery {
                gauge_value: 0.92,
                is_plugged: true,
            })
        );
        assert_eq!(
            parsed.right,
            Some(ControllerBattery {
                gauge_value: 1.0,
                is_plugged: true,
            })
        );
    }

    #[test]
    fn returns_empty_for_missing_service_output() {
        assert_eq!(
            parse_ovr_remote_service_batteries("Can't find service: OVRRemoteService\n"),
            QuestControllerBatteries::default()
        );
    }
}

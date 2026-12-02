//! Device enumeration and selection.

use cpal::traits::{DeviceTrait, HostTrait};

use crate::error::AudioError;

fn name_of(dev: &cpal::Device) -> Option<String> {
    dev.description().ok().map(|d| d.name().to_owned())
}

/// Name of the system's default output device, if there is one. Does not open it.
pub fn default_output_name() -> Option<String> {
    cpal::default_host()
        .default_output_device()
        .and_then(|d| name_of(&d))
}

/// Names of all input devices on the default host.
pub fn list_input_devices() -> Result<Vec<String>, AudioError> {
    let devices = cpal::default_host()
        .input_devices()
        .map_err(|e| AudioError::from_cpal(&e, true))?;
    Ok(devices.filter_map(|d| name_of(&d)).collect())
}

/// Names of all output devices on the default host.
pub fn list_output_devices() -> Result<Vec<String>, AudioError> {
    let devices = cpal::default_host()
        .output_devices()
        .map_err(|e| AudioError::from_cpal(&e, false))?;
    Ok(devices.filter_map(|d| name_of(&d)).collect())
}

/// Pick an input device by exact name; fall back to the default (with a warning) if it is
/// not found, and use the default directly when `name` is `None`.
pub(crate) fn select_input(name: Option<&str>) -> Result<cpal::Device, AudioError> {
    let host = cpal::default_host();
    if let Some(wanted) = name {
        match host.input_devices() {
            Ok(mut devices) => {
                if let Some(dev) = devices.find(|d| name_of(d).as_deref() == Some(wanted)) {
                    return Ok(dev);
                }
                tracing::warn!(device = wanted, "input device not found; using the default");
            }
            Err(e) => tracing::warn!(error = %e, "cannot list input devices; using the default"),
        }
    }
    host.default_input_device().ok_or(AudioError::NoInputDevice)
}

/// Name fragments (lowercase) that identify a Bluetooth audio device on their own.
const BT_NAME_MARKERS: &[&str] = &[
    "airpods",
    "bluetooth",
    "beats",
    "powerbeats",
    "galaxy buds",
    "wh-1000",
    "wf-1000",
];
/// Weaker marker: plenty of USB headsets say "headset" too, so it only counts when the device
/// has no identifier that says otherwise.
const BT_WEAK_MARKER: &str = "headset";

/// Does the CoreAudio UID look like a Bluetooth address (`AA-BB-CC-DD-EE-FF[:input]`)?
///
/// CoreAudio names Bluetooth devices by the peer's MAC address, which is the one reliable,
/// safe-to-read signal cpal exposes (it reports no transport type on macOS).
fn uid_is_bluetooth_address(uid: &str) -> bool {
    let base = uid.split(':').next().unwrap_or(uid);
    let parts: Vec<&str> = base.split('-').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Heuristic: is this input device a Bluetooth one (HFP downgrade risk)?
///
/// `uid` is the CoreAudio device UID when known.
pub(crate) fn looks_bluetooth(name: &str, uid: Option<&str>) -> bool {
    let lower = name.to_lowercase();
    if uid.is_some_and(uid_is_bluetooth_address) {
        return true;
    }
    if BT_NAME_MARKERS.iter().any(|m| lower.contains(m)) {
        return true;
    }
    uid.is_none() && lower.contains(BT_WEAK_MARKER) && !lower.contains("usb")
}

/// Heuristic: is this the machine's built-in microphone?
pub(crate) fn looks_builtin(name: &str, uid: Option<&str>) -> bool {
    let lower = name.to_lowercase();
    uid.is_some_and(|u| u.to_lowercase().contains("builtin"))
        || ["macbook", "built-in", "imac", "mac studio"]
            .iter()
            .any(|m| lower.contains(m))
}

/// The input device a stream will use, with what we know about it.
pub(crate) struct SelectedInput {
    pub device: cpal::Device,
    pub name: String,
    /// The device is Bluetooth (and was kept).
    pub bluetooth: bool,
    /// A Bluetooth device was replaced by a built-in or other non-Bluetooth input.
    pub avoided_bluetooth: bool,
}

fn uid_of(dev: &cpal::Device) -> Option<String> {
    dev.id().ok().map(|id| id.id().to_owned())
}

/// Like [`select_input`], but when `avoid_bluetooth` is set and the pick is Bluetooth, use the
/// built-in microphone instead (or, failing that, the first non-Bluetooth input). Opening a
/// Bluetooth microphone switches headphones from the high-quality A2DP profile to the
/// low-quality hands-free one for as long as it is open, which is not worth it for an
/// always-on wake word.
pub(crate) fn select_input_avoiding(
    name: Option<&str>,
    avoid_bluetooth: bool,
) -> Result<SelectedInput, AudioError> {
    let picked = select_input(name)?;
    let picked_name = name_of(&picked).unwrap_or_default();
    let bluetooth = looks_bluetooth(&picked_name, uid_of(&picked).as_deref());
    if !(avoid_bluetooth && bluetooth) {
        return Ok(SelectedInput {
            device: picked,
            name: picked_name,
            bluetooth,
            avoided_bluetooth: false,
        });
    }
    let candidates: Vec<(cpal::Device, String, Option<String>)> = cpal::default_host()
        .input_devices()
        .map(|it| {
            it.filter_map(|d| {
                let n = name_of(&d)?;
                let uid = uid_of(&d);
                Some((d, n, uid))
            })
            .filter(|(_, n, uid)| !looks_bluetooth(n, uid.as_deref()))
            .collect()
        })
        .unwrap_or_default();
    let pick = candidates
        .iter()
        .position(|(_, n, uid)| looks_builtin(n, uid.as_deref()))
        .unwrap_or(0);
    if let Some((device, alt_name, _)) = candidates.into_iter().nth(pick) {
        return Ok(SelectedInput {
            device,
            name: alt_name,
            bluetooth: false,
            avoided_bluetooth: true,
        });
    }
    tracing::warn!(
        device = %picked_name,
        "the input is Bluetooth and no other microphone exists; using it anyway"
    );
    Ok(SelectedInput {
        device: picked,
        name: picked_name,
        bluetooth: true,
        avoided_bluetooth: false,
    })
}

/// Pick an output device by exact name; fall back to the default (with a warning).
pub(crate) fn select_output(name: Option<&str>) -> Result<cpal::Device, AudioError> {
    let host = cpal::default_host();
    if let Some(wanted) = name {
        match host.output_devices() {
            Ok(mut devices) => {
                if let Some(dev) = devices.find(|d| name_of(d).as_deref() == Some(wanted)) {
                    return Ok(dev);
                }
                tracing::warn!(
                    device = wanted,
                    "output device not found; using the default"
                );
            }
            Err(e) => tracing::warn!(error = %e, "cannot list output devices; using the default"),
        }
    }
    host.default_output_device()
        .ok_or(AudioError::NoOutputDevice)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bluetooth_by_uid_and_name() {
        assert!(looks_bluetooth("Son's AirPods Pro", None));
        assert!(looks_bluetooth("WH-1000XM5", None));
        assert!(looks_bluetooth("Anything", Some("AC-DC-12-34-56-78:input")));
        assert!(looks_bluetooth("Anything", Some("AC-DC-12-34-56-78")));
        assert!(looks_bluetooth("Beats Studio Buds", Some("whatever")));
        assert!(!looks_bluetooth(
            "MacBook Pro Microphone",
            Some("BuiltInMicrophoneDevice")
        ));
        assert!(!looks_bluetooth("Logitech USB Headset", None));
        // "Headset" alone is only weak evidence, and a UID that is not an address rules it out.
        assert!(looks_bluetooth("Jabra Headset", None));
        assert!(!looks_bluetooth(
            "Jabra Headset",
            Some("AppleUSBAudioEngine:Jabra:1")
        ));
        assert!(!looks_bluetooth(
            "Scarlett 2i2",
            Some("AppleUSBAudioEngine:Focusrite:2")
        ));
    }

    #[test]
    fn builtin_by_uid_and_name() {
        assert!(looks_builtin("MacBook Pro Microphone", None));
        assert!(looks_builtin("Whatever", Some("BuiltInMicrophoneDevice")));
        assert!(!looks_builtin(
            "Logitech USB Headset",
            Some("AppleUSBAudioEngine:x")
        ));
    }

    /// Lists the machine's real inputs with the heuristics' verdicts (no stream is opened):
    /// `cargo test --release -p emily-audio -- --ignored --nocapture real_inputs`.
    #[test]
    #[ignore = "reads the machine's audio devices"]
    fn real_inputs_are_classified() {
        for d in cpal::default_host().input_devices().unwrap() {
            let name = name_of(&d).unwrap_or_default();
            let uid = uid_of(&d);
            println!(
                "{name:<32} uid={uid:?} bluetooth={} builtin={}",
                looks_bluetooth(&name, uid.as_deref()),
                looks_builtin(&name, uid.as_deref())
            );
        }
        let sel = select_input_avoiding(None, true).unwrap();
        println!(
            "avoid-bluetooth pick: {} (avoided={})",
            sel.name, sel.avoided_bluetooth
        );
    }
}

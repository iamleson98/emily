//! `volume`: the computer's output volume and mute, through Core Audio (`IAudioEndpointVolume`
//! of the default speakers, the same volume as the taskbar slider).

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::enum_field;
use crate::error::AgentError;
use crate::tools::win::ps;
use crate::tools::{Tool, ToolContext};

const ACTIONS: &[&str] = &["get", "set", "up", "down", "mute", "unmute"];
const STEP: i64 = 10;

/// Arguments `EMILY_OP` (get | set | mute | unmute) and `EMILY_LEVEL` (0-100, for `set`).
/// Output: `get` gives "<volume>\t<muted>"; the others "ok".
pub(super) const SCRIPT: &str = r##"$cs = @'
using System;
using System.Runtime.InteropServices;

[ComImport, Guid("5CDF2C82-841E-4546-9722-0CF74078229A"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
public interface IEmilyEndpointVolume
{
    int RegisterControlChangeNotify(IntPtr notify);
    int UnregisterControlChangeNotify(IntPtr notify);
    int GetChannelCount(out uint count);
    int SetMasterVolumeLevel(float level, IntPtr context);
    int SetMasterVolumeLevelScalar(float level, IntPtr context);
    int GetMasterVolumeLevel(out float level);
    int GetMasterVolumeLevelScalar(out float level);
    int SetChannelVolumeLevel(uint channel, float level, IntPtr context);
    int SetChannelVolumeLevelScalar(uint channel, float level, IntPtr context);
    int GetChannelVolumeLevel(uint channel, out float level);
    int GetChannelVolumeLevelScalar(uint channel, out float level);
    int SetMute([MarshalAs(UnmanagedType.Bool)] bool mute, IntPtr context);
    int GetMute([MarshalAs(UnmanagedType.Bool)] out bool mute);
    int GetVolumeStepInfo(out uint step, out uint stepCount);
    int VolumeStepUp(IntPtr context);
    int VolumeStepDown(IntPtr context);
    int QueryHardwareSupport(out uint mask);
    int GetVolumeRange(out float min, out float max, out float increment);
}

[ComImport, Guid("D666063F-1587-4E43-81F1-B948E807363F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
public interface IEmilyDevice
{
    int Activate(ref Guid iid, int clsCtx, IntPtr activationParams, [MarshalAs(UnmanagedType.IUnknown)] out object iface);
}

[ComImport, Guid("A95664D2-9614-4F35-A746-DE8DB63617E6"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
public interface IEmilyDeviceEnumerator
{
    int EnumAudioEndpoints(int dataFlow, int stateMask, out IntPtr devices);
    int GetDefaultAudioEndpoint(int dataFlow, int role, out IEmilyDevice device);
}

[ComImport, Guid("BCDE0395-E52F-467C-8E3D-C4579291692E")]
public class EmilyDeviceEnumeratorClass
{
}

public static class EmilyVolume
{
    static IEmilyEndpointVolume Endpoint()
    {
        IEmilyDeviceEnumerator enumerator = (IEmilyDeviceEnumerator)(new EmilyDeviceEnumeratorClass());
        IEmilyDevice device;
        Marshal.ThrowExceptionForHR(enumerator.GetDefaultAudioEndpoint(0, 1, out device));
        Guid iid = new Guid("5CDF2C82-841E-4546-9722-0CF74078229A");
        object endpoint;
        Marshal.ThrowExceptionForHR(device.Activate(ref iid, 23, IntPtr.Zero, out endpoint));
        return (IEmilyEndpointVolume)endpoint;
    }

    public static string Get()
    {
        IEmilyEndpointVolume ep = Endpoint();
        float level;
        bool muted;
        Marshal.ThrowExceptionForHR(ep.GetMasterVolumeLevelScalar(out level));
        Marshal.ThrowExceptionForHR(ep.GetMute(out muted));
        int percent = (int)Math.Round(level * 100.0);
        return percent.ToString() + "\t" + (muted ? "true" : "false");
    }

    public static void SetLevel(int percent)
    {
        if (percent < 0) { percent = 0; }
        if (percent > 100) { percent = 100; }
        Marshal.ThrowExceptionForHR(Endpoint().SetMasterVolumeLevelScalar(percent / 100.0f, IntPtr.Zero));
    }

    public static void SetMute(bool mute)
    {
        Marshal.ThrowExceptionForHR(Endpoint().SetMute(mute, IntPtr.Zero));
    }
}
'@
Add-Type -TypeDefinition $cs
try {
  switch ($env:EMILY_OP) {
    'get' { [EmilyVolume]::Get() }
    'set' { [EmilyVolume]::SetLevel([int]$env:EMILY_LEVEL); 'ok' }
    'mute' { [EmilyVolume]::SetMute($true); 'ok' }
    'unmute' { [EmilyVolume]::SetMute($false); 'ok' }
    default { throw 'unknown operation' }
  }
} catch {
  throw ('there is no usable audio output: ' + $_.Exception.Message)
}
"##;

/// Parse the `get` reply into (volume, muted). The volume is `None` when the reply has no
/// number (kept for the same shape as the Mac tool).
pub(crate) fn parse_state(raw: &str) -> (Option<i64>, bool) {
    let mut parts = raw.split('\t');
    let volume = parts.next().and_then(|v| v.trim().parse::<i64>().ok());
    let muted = parts.next().is_some_and(|m| m.trim() == "true");
    (volume, muted)
}

/// Clamp a requested level to 0..=100, rejecting non-integers.
pub(crate) fn level_arg(input: &Value) -> Result<i64, AgentError> {
    let v = input
        .get("level")
        .ok_or_else(|| AgentError::tool("`set` needs a `level` from 0 to 100"))?;
    let n = v
        .as_i64()
        .or_else(|| v.as_f64().map(|f| f.round() as i64))
        .ok_or_else(|| AgentError::tool("`level` must be a number from 0 to 100"))?;
    if (0..=100).contains(&n) {
        Ok(n)
    } else {
        Err(AgentError::tool("`level` must be between 0 and 100"))
    }
}

/// New level after a step up or down.
pub(crate) fn stepped(current: i64, up: bool) -> i64 {
    (if up { current + STEP } else { current - STEP }).clamp(0, 100)
}

fn describe(volume: Option<i64>, muted: bool) -> String {
    match (volume, muted) {
        (Some(v), true) => format!("Volume is {v}%, muted."),
        (Some(v), false) => format!("Volume is {v}%."),
        (None, true) => "Output is muted.".into(),
        (None, false) => "Output volume is not adjustable on this device.".into(),
    }
}

async fn state() -> Result<(Option<i64>, bool), AgentError> {
    let raw = ps::run(SCRIPT, &[("EMILY_OP", "get")], ps::DEFAULT_TIMEOUT).await?;
    Ok(parse_state(&raw))
}

async fn set_level(level: i64) -> Result<(), AgentError> {
    ps::run(
        SCRIPT,
        &[("EMILY_OP", "set"), ("EMILY_LEVEL", &level.to_string())],
        ps::DEFAULT_TIMEOUT,
    )
    .await
    .map(|_| ())
}

/// The `volume` tool.
pub struct Volume;

#[async_trait]
impl Tool for Volume {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "volume".into(),
            description: "Read or change the computer's output volume: get, set (with `level` \
                          0-100), up or down (by 10), mute, unmute."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ACTIONS},
                    "level": {"type": "integer", "minimum": 0, "maximum": 100,
                              "description": "Target volume for `set`."}
                },
                "required": ["action"],
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        match enum_field(&input, "action", ACTIONS)?.as_str() {
            "get" => {
                let (v, m) = state().await?;
                Ok(describe(v, m))
            }
            "set" => {
                let level = level_arg(&input)?;
                set_level(level).await?;
                Ok(format!("Volume set to {level}%."))
            }
            action @ ("up" | "down") => {
                let (current, _) = state().await?;
                let current = current.ok_or_else(|| {
                    AgentError::tool("this output device has no adjustable volume")
                })?;
                let level = stepped(current, action == "up");
                set_level(level).await?;
                Ok(format!("Volume {action} to {level}%."))
            }
            action => {
                let mute = action == "mute";
                ps::run(
                    SCRIPT,
                    &[("EMILY_OP", if mute { "mute" } else { "unmute" })],
                    ps::DEFAULT_TIMEOUT,
                )
                .await?;
                Ok(if mute { "Muted." } else { "Unmuted." }.into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_state() {
        assert_eq!(parse_state("45\tfalse"), (Some(45), false));
        assert_eq!(parse_state("0\ttrue"), (Some(0), true));
        assert_eq!(parse_state("missing value\tfalse"), (None, false));
    }

    #[test]
    fn validates_level() {
        assert_eq!(level_arg(&json!({"level": 30})).unwrap(), 30);
        assert_eq!(level_arg(&json!({"level": 30.4})).unwrap(), 30);
        assert!(level_arg(&json!({"level": 101})).is_err());
        assert!(level_arg(&json!({"level": -1})).is_err());
        assert!(level_arg(&json!({"level": "loud"})).is_err());
        assert!(level_arg(&json!({})).is_err());
    }

    #[test]
    fn steps_clamp() {
        assert_eq!(stepped(95, true), 100);
        assert_eq!(stepped(5, false), 0);
        assert_eq!(stepped(50, true), 60);
    }

    #[test]
    fn flags_and_text() {
        assert!(!Volume.sensitive());
        assert!(!Volume.untrusted());
        assert_eq!(describe(Some(40), true), "Volume is 40%, muted.");
    }

    #[tokio::test]
    async fn rejects_bad_input_before_running() {
        let ctx = crate::testutil::test_ctx(std::path::Path::new("."));
        assert!(Volume.call(json!({"action": "set"}), &ctx).await.is_err());
        assert!(
            Volume
                .call(json!({"action": "set", "level": 500}), &ctx)
                .await
                .is_err()
        );
        assert!(Volume.call(json!({"action": "boom"}), &ctx).await.is_err());
    }
}

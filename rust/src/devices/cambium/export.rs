//! Check that an ePMP native export is complete before Manager keeps it.

use super::{Generation, Json, PollError, Role, Value, flag, property_map, radio_role};

// Require the settings that the 4600 5.10.4, 4616 5.11.1, Force 300-25 5.11.1
// and 3000L 4.6.2 exports share. AX exports also carry `AX_EXPORT_SETTINGS`.
pub(super) const REQUIRED_EXPORT_SETTINGS: &[&str] = &[
    "cambiumDeviceAgentCNSURL",
    "cambiumDeviceAgentEnable",
    "cambiumDeviceAgentMGMTRoutingEnable",
    "cambiumDeviceAgentZeroTouchEnable",
    "cambiumGPSConfigResetTimeout",
    "cambiumSSHServerEnable",
    "cambiumTelnetServerEnable",
    "mgmtIFEnable",
    "mgmtIFIPAddressMode",
    "mgmtIFNetmask",
    "mgmtIFVLAN",
    "mgmtVLANEnable",
    "mgmtVLANVID",
    "networkBridgeIPAddressMode",
    "networkBridgeNetmask",
    "networkLanNetmask",
    "networkMode",
    "networkWanNetmask",
    "snmpProtocolVersion",
    "syslogServerIPFirst",
    "syslogServerLogDA",
    "syslogServerLogMask",
    "syslogServerLogToWeb",
    "systemConfigMinAntGain",
    "systemConfigPreheatStopTemp",
    "systemConfigPreheatStopTimeout",
    "systemNtpServerIPMode",
    "wirelessDeviceCountryCode",
    "wirelessInterfaceScanFrequencyBandwidth",
    "wirelessInterfaceTDDAntennaGain",
];
pub(super) const AX_EXPORT_SETTINGS: [&str; 1] = ["cambiumGPSConfigPrioritizeUSB"];

pub(super) fn validate_export(
    export: &Json,
    props: &Json,
    role: Role,
    generation: Generation,
) -> Result<(), PollError> {
    let exported = property_map(export, "device_props").ok_or(PollError::IncompleteExport)?;
    if export
        .get("success")
        .is_some_and(|value| !flag(Some(value), 1))
        || property_map(export, "template_props").is_none()
        || REQUIRED_EXPORT_SETTINGS
            .iter()
            .chain(
                AX_EXPORT_SETTINGS
                    .iter()
                    .filter(|_| generation == Generation::Ax),
            )
            .any(|key| {
                !matches!(
                    exported.get(*key),
                    Some(Value::String(_) | Value::Number(_))
                )
            })
        || radio_role(exported) != Some(role)
        || props
            .get("systemConfigDeviceName")
            .is_some_and(|name| exported.get("systemConfigDeviceName") != Some(name))
    {
        return Err(PollError::IncompleteExport);
    }
    Ok(())
}

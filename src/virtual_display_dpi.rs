#[cfg(windows)]
use windows::Win32::Devices::Display::DISPLAYCONFIG_PATH_INFO;

const SCALE_PERCENTAGES: [u32; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

fn scale_steps(minimum: i32, maximum: i32) -> Option<&'static [u32]> {
    // Windows reports offsets relative to its recommended scale, with 100% at minimum.
    if minimum > 0 || maximum < 0 {
        return None;
    }
    let steps = usize::try_from(i64::from(maximum) - i64::from(minimum) + 1).ok()?;
    SCALE_PERCENTAGES.get(..steps)
}

fn supported_scale(requested: u32, minimum: i32, maximum: i32) -> Option<(i32, u32)> {
    scale_steps(minimum, maximum)?
        .iter()
        .copied()
        .enumerate()
        .min_by_key(|(_, percentage)| percentage.abs_diff(requested))
        .map(|(index, percentage)| (minimum + index as i32, percentage))
}

fn reported_scale(minimum: i32, current: i32, maximum: i32) -> Option<u32> {
    let index = usize::try_from(i64::from(current) - i64::from(minimum)).ok()?;
    scale_steps(minimum, maximum)?.get(index).copied()
}

#[cfg(windows)]
fn same_output(a: &DISPLAYCONFIG_PATH_INFO, b: &DISPLAYCONFIG_PATH_INFO) -> bool {
    a.sourceInfo.adapterId == b.sourceInfo.adapterId
        && a.sourceInfo.id == b.sourceInfo.id
        && a.targetInfo.adapterId == b.targetInfo.adapterId
        && a.targetInfo.id == b.targetInfo.id
}

#[cfg(windows)]
pub(crate) struct ScaleChange {
    path: DISPLAYCONFIG_PATH_INFO,
    original: u32,
}

#[cfg(windows)]
static CHANGES: std::sync::Mutex<std::collections::BTreeMap<String, ScaleChange>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

#[cfg(windows)]
pub fn apply(device_name: &str, requested: u32) -> hbb_common::ResultType<u32> {
    configure_scale(device_name, Some(requested), &find_path(device_name)?)
}

#[cfg(windows)]
pub fn snapshot(name: &str) -> hbb_common::ResultType<ScaleChange> {
    let path = find_path(name)?;
    // Capture the original percentage before a resolution change can alter
    // Windows' recommended DPI and relative offsets.
    let original = configure_scale(name, None, &path)?;
    Ok(ScaleChange { path, original })
}

#[cfg(windows)]
pub fn apply_temporary(
    name: &str,
    requested: u32,
    before: ScaleChange,
) -> hbb_common::ResultType<u32> {
    let path = before.path;
    // Keep the first scale for this output even after repeated changes or a
    // timeout while waiting for Windows to confirm the new scale.
    {
        let mut changes = CHANGES.lock().unwrap();
        if !changes
            .get(name)
            .is_some_and(|old| same_output(&old.path, &path))
        {
            changes.insert(name.to_owned(), before);
        }
    }
    configure_scale(name, Some(requested), &path)
}

#[cfg(windows)]
pub fn restore_scales() {
    let changes = std::mem::take(&mut *CHANGES.lock().unwrap());
    for (name, change) in changes {
        match configure_scale(&name, Some(change.original), &change.path) {
            Ok(actual) if actual == change.original => {}
            Ok(actual) => hbb_common::log::warn!(
                "Windows restored {name} to {actual}% instead of {}%",
                change.original
            ),
            Err(err) => hbb_common::log::warn!("Failed to restore scaling on {name}: {err}"),
        }
    }
}

#[cfg(windows)]
fn configure_scale(
    device_name: &str,
    requested: Option<u32>,
    path: &DISPLAYCONFIG_PATH_INFO,
) -> hbb_common::ResultType<u32> {
    use hbb_common::anyhow::bail;
    use windows::Win32::Devices::Display::{
        DisplayConfigGetDeviceInfo, DisplayConfigSetDeviceInfo, DISPLAYCONFIG_DEVICE_INFO_HEADER,
        DISPLAYCONFIG_DEVICE_INFO_TYPE,
    };
    // Windows uses these private DisplayConfig packet types for its per-source scaling.
    // https://github.com/lihas/windows-DPI-scaling-sample
    const GET_SCALE: DISPLAYCONFIG_DEVICE_INFO_TYPE = DISPLAYCONFIG_DEVICE_INFO_TYPE(-3);
    const SET_SCALE: DISPLAYCONFIG_DEVICE_INFO_TYPE = DISPLAYCONFIG_DEVICE_INFO_TYPE(-4);
    #[repr(C)]
    struct GetScale {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
        minimum: i32,
        current: i32,
        maximum: i32,
    }
    #[repr(C)]
    struct SetScale {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
        relative: i32,
    }

    let source = path.sourceInfo;
    let verify_path = || -> hbb_common::ResultType<()> {
        // The active path list can be temporarily unavailable while Windows applies a mode.
        let current = find_path(device_name)?;
        if !same_output(&current, path) {
            bail!("The Windows display changed while applying scaling.");
        }
        Ok(())
    };
    let header = |packet_type, size: usize| DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: packet_type,
        size: size as u32,
        adapterId: source.adapterId,
        id: source.id,
    };
    let mut scale = GetScale {
        header: header(GET_SCALE, std::mem::size_of::<GetScale>()),
        minimum: 0,
        current: 0,
        maximum: 0,
    };
    const MAX_SCALE_RECHECKS: usize = 5;
    let mut last_request = None;
    for attempt in 0..=MAX_SCALE_RECHECKS {
        verify_path()?;
        let status = unsafe { DisplayConfigGetDeviceInfo(&mut scale.header) };
        if status != 0 {
            if attempt == 0 {
                bail!("Windows did not report display scaling (error {status}).");
            }
        } else if (scale.minimum..=scale.maximum).contains(&scale.current) {
            let actual = reported_scale(scale.minimum, scale.current, scale.maximum);
            let Some(requested) = requested else {
                verify_path()?;
                return actual.ok_or_else(|| {
                    hbb_common::anyhow::anyhow!("Unsupported Windows scale range.")
                });
            };
            let Some((relative, percentage)) =
                supported_scale(requested, scale.minimum, scale.maximum)
            else {
                bail!("Windows reported an unsupported display scale range.");
            };
            if actual == Some(percentage) {
                verify_path()?;
                return Ok(percentage);
            }
            // A mode change can change the recommended scale and the offset for
            // the same percentage. Send a new request only if that range changed.
            let request = (scale.minimum, scale.maximum, relative);
            if attempt < MAX_SCALE_RECHECKS && last_request != Some(request) {
                let target = SetScale {
                    header: header(SET_SCALE, std::mem::size_of::<SetScale>()),
                    relative,
                };
                verify_path()?;
                let status = unsafe { DisplayConfigSetDeviceInfo(&target.header) };
                if status != 0 {
                    bail!("Windows rejected display scaling (error {status}).");
                }
                last_request = Some(request);
            }
        } else if attempt == 0 {
            bail!("The display is using a custom Windows scale.");
        }
        if attempt < MAX_SCALE_RECHECKS {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    bail!("Windows did not confirm the new display scale.")
}

#[cfg(windows)]
fn find_path(device_name: &str) -> hbb_common::ResultType<DISPLAYCONFIG_PATH_INFO> {
    use hbb_common::anyhow::bail;
    use std::time::{Duration, Instant};

    // A new mode can appear in the GDI settings before its active display path.
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        if let Some(path) = query_path(device_name)? {
            return Ok(path);
        }
        if Instant::now() >= deadline {
            bail!("The display has no active Windows source.");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(windows)]
fn query_path(device_name: &str) -> hbb_common::ResultType<Option<DISPLAYCONFIG_PATH_INFO>> {
    use hbb_common::anyhow::bail;
    use windows::Win32::Devices::Display::{
        DisplayConfigGetDeviceInfo, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
        DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    };

    let Some(paths) = crate::platform::windows::query_active_display_paths()? else {
        return Ok(None);
    };
    let mut found = None;
    for path in paths {
        let source = path.sourceInfo;
        let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: source.adapterId,
                id: source.id,
            },
            ..Default::default()
        };
        if unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } == 0
            && String::from_utf16_lossy(&name.viewGdiDeviceName)
                .trim_end_matches('\0')
                .eq_ignore_ascii_case(device_name.trim_end_matches('\0'))
        {
            if found.is_some() {
                bail!("Scaling a mirrored display is unavailable.");
            }
            found = Some(path);
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chooses_a_scale_within_the_actual_monitor_range() {
        assert_eq!(supported_scale(150, -2, 3), Some((0, 150)));
        assert_eq!(supported_scale(200, -1, 1), Some((1, 150)));
        assert_eq!(supported_scale(75, -1, 2), Some((-1, 100)));
        assert_eq!(supported_scale(188, -3, 2), Some((1, 200)));
        assert_eq!(supported_scale(125, 1, 1), None);
        assert_eq!(supported_scale(125, i32::MIN, i32::MAX), None);
    }

    #[test]
    fn interprets_the_current_offset_using_the_reported_scale_range() {
        assert_eq!(reported_scale(-2, 2, 3), Some(200));
        assert_eq!(reported_scale(-3, 2, 2), Some(225));
        assert_eq!(reported_scale(-1, 3, 4), Some(200));
        assert_eq!(reported_scale(-3, 3, 2), None);
        assert_eq!(reported_scale(i32::MIN, i32::MAX, i32::MAX), None);
    }
}

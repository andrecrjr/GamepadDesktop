//! Detects physical mouse/keyboard use so the gamepad can yield to it.
//! Without read access to /dev/input this silently detects nothing.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use evdev::{Device, EventType, KeyCode, RelativeAxisCode};
use rustix::event::{PollFd, PollFlags, Timespec, poll};

const RESCAN_INTERVAL: Duration = Duration::from_secs(3);
const POLL_TIMEOUT: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 500_000_000,
};

pub(crate) struct PhysicalInput {
    used: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl PhysicalInput {
    pub(crate) fn start() -> Self {
        let used = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (thread_used, thread_stop) = (Arc::clone(&used), Arc::clone(&stop));
        let _ = thread::Builder::new()
            .name("physical-input".to_owned())
            .spawn(move || watch(&thread_used, &thread_stop));
        Self { used, stop }
    }

    /// Returns whether a physical mouse/keyboard was used since the last call.
    pub(crate) fn take(&self) -> bool {
        self.used.swap(false, Ordering::AcqRel)
    }
}

impl Drop for PhysicalInput {
    fn drop(&mut self) {
        // The thread notices within one poll timeout; do not block shutdown on it.
        self.stop.store(true, Ordering::Release);
    }
}

/// USB/Bluetooth vendor and product id.
type DeviceId = (u16, u16);

/// Keyboards, mice and touchpads; never our own virtual devices, a gamepad or
/// a gamepad's extra nodes (a DualSense touchpad has BTN_LEFT but no BTN_SOUTH).
fn is_watched(
    name: &str,
    keyboard_or_pointer: bool,
    gamepad: bool,
    id: DeviceId,
    gamepads: &HashSet<DeviceId>,
) -> bool {
    !name.starts_with("Gamepad Desktop")
        && keyboard_or_pointer
        && !gamepad
        && !gamepads.contains(&id)
}

fn device_id(device: &Device) -> DeviceId {
    let id = device.input_id();
    (id.vendor(), id.product())
}

fn watch(used: &AtomicBool, stop: &AtomicBool) {
    let mut devices: HashMap<PathBuf, Device> = HashMap::new();
    let mut ignored: HashSet<PathBuf> = HashSet::new();
    let mut gamepads: HashSet<DeviceId> = HashSet::new();
    let mut next_scan = Instant::now();
    while !stop.load(Ordering::Acquire) {
        if Instant::now() >= next_scan {
            next_scan = Instant::now() + RESCAN_INTERVAL;
            rescan(&mut devices, &mut ignored, &mut gamepads);
        }
        if devices.is_empty() {
            thread::sleep(Duration::from_millis(500));
            continue;
        }
        let paths: Vec<PathBuf> = devices.keys().cloned().collect();
        let ready: Vec<bool> = {
            let mut fds: Vec<PollFd> = paths
                .iter()
                .map(|path| PollFd::new(&devices[path], PollFlags::IN))
                .collect();
            if poll(&mut fds, Some(&POLL_TIMEOUT)).unwrap_or(0) == 0 {
                continue;
            }
            fds.iter().map(|fd| !fd.revents().is_empty()).collect()
        };
        for (path, ready) in paths.into_iter().zip(ready) {
            if !ready {
                continue;
            }
            let device = devices.get_mut(&path).expect("tracked device");
            let unplugged = match device.fetch_events() {
                Ok(events) => {
                    if events.into_iter().any(|event| {
                        matches!(
                            event.event_type(),
                            EventType::KEY | EventType::RELATIVE | EventType::ABSOLUTE
                        )
                    }) {
                        used.store(true, Ordering::Release);
                    }
                    false
                }
                Err(error) => error.kind() != std::io::ErrorKind::WouldBlock,
            };
            if unplugged {
                // Forget it so a new device on this path is picked up.
                devices.remove(&path);
            }
        }
    }
}

fn rescan(
    devices: &mut HashMap<PathBuf, Device>,
    ignored: &mut HashSet<PathBuf>,
    gamepads: &mut HashSet<DeviceId>,
) {
    let Ok(entries) = fs::read_dir("/dev/input") else {
        return;
    };
    let present: HashSet<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("event"))
        })
        .collect();
    devices.retain(|path, _| present.contains(path));
    ignored.retain(|path| present.contains(path));
    // Open every new node first: a controller's touchpad may enumerate
    // before its gamepad node.
    let mut opened = Vec::new();
    for path in present {
        if devices.contains_key(&path) || ignored.contains(&path) {
            continue;
        }
        match Device::open(&path) {
            Ok(device) => {
                if has_key(&device, KeyCode::BTN_SOUTH) {
                    gamepads.insert(device_id(&device));
                }
                opened.push((path, device));
            }
            Err(_) => {
                ignored.insert(path);
            }
        }
    }
    // A gamepad that appeared now also excludes nodes watched earlier.
    let late: Vec<PathBuf> = devices
        .iter()
        .filter(|(_, device)| gamepads.contains(&device_id(device)))
        .map(|(path, _)| path.clone())
        .collect();
    for path in late {
        devices.remove(&path);
        ignored.insert(path);
    }
    for (path, device) in opened {
        let pointer = device
            .supported_relative_axes()
            .is_some_and(|axes| axes.contains(RelativeAxisCode::REL_X));
        let watched = is_watched(
            device.name().unwrap_or_default(),
            has_key(&device, KeyCode::KEY_A) || has_key(&device, KeyCode::BTN_LEFT) || pointer,
            has_key(&device, KeyCode::BTN_SOUTH),
            device_id(&device),
            gamepads,
        ) && device.set_nonblocking(true).is_ok();
        if watched {
            devices.insert(path, device);
        } else {
            ignored.insert(path);
        }
    }
}

fn has_key(device: &Device, key: KeyCode) -> bool {
    device
        .supported_keys()
        .is_some_and(|keys| keys.contains(key))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::is_watched;

    const KEYBOARD: (u16, u16) = (0x0001, 0x0001);
    const DUALSENSE: (u16, u16) = (0x054c, 0x0ce6);

    #[test]
    fn watches_keyboards_and_mice_but_not_our_devices_or_gamepads() {
        let none = HashSet::new();
        assert!(is_watched(
            "AT Translated Set 2 keyboard",
            true,
            false,
            KEYBOARD,
            &none
        ));
        assert!(is_watched(
            "Logitech USB Optical Mouse",
            true,
            false,
            (0x046d, 0xc077),
            &none
        ));
        assert!(!is_watched(
            "Gamepad Desktop Mouse",
            true,
            false,
            (0, 0),
            &none
        ));
        assert!(!is_watched(
            "Gamepad Desktop Keyboard",
            true,
            false,
            (0, 0),
            &none
        ));
        assert!(!is_watched(
            "Xbox Wireless Controller",
            true,
            true,
            (0x045e, 0x0b13),
            &none
        ));
        assert!(!is_watched("Power Button", false, false, (0, 1), &none));
    }

    #[test]
    fn ignores_a_controller_touchpad_but_not_a_laptop_touchpad() {
        let gamepads = HashSet::from([DUALSENSE]);
        // The DualSense touchpad is a separate evdev node with BTN_LEFT, no BTN_SOUTH.
        assert!(!is_watched(
            "Sony Interactive Entertainment DualSense Wireless Controller Touchpad",
            true,
            false,
            DUALSENSE,
            &gamepads,
        ));
        assert!(is_watched(
            "SYNA8004:00 06CB:CD8B Touchpad",
            true,
            false,
            (0x06cb, 0xcd8b),
            &gamepads
        ));
    }
}

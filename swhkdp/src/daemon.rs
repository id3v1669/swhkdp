use crate::config::Value;
use clap::Parser;
use config::Hotkey;
use evdev::{AttributeSet, Device, EventSummary, KeyCode};
use nix::unistd::Uid;
use signal_hook::consts::signal::*;
use signal_hook_tokio::Signals;
#[cfg(feature = "macro")]
use std::sync::Arc;
#[cfg(feature = "macro")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    collections::HashMap,
    error::Error,
    fs,
    io::prelude::*,
    os::unix::io::AsRawFd,
    path::{Path, PathBuf},
    process::exit,
};
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::select;
use tokio::time::Duration;
use tokio::time::{Instant, sleep};
use tokio_stream::{StreamExt, StreamMap};
use tokio_udev::{AsyncMonitorSocket, EventType, MonitorBuilder};

// shouldn't be reached
// TODO: #shrink
const IPC_QUEUE_CAP: usize = 256;

/// The fixed system config path. In release builds this is the only config
const RELEASE_CONFIG_PATH: &str = "/etc/swhkdp/config.kdl";

/// Watch mode timeout
const WATCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Config written when no config file exists.
const DEFAULT_CONFIG: &str = r#"// Default swhkdp config
master {
  // Toggle watch mode: helper to understand what keys you press.
  // Press Esc or the hotkey again to leave. It also auto-exits after 30s.
  KEY_LEFTMETA+KEY_LEFTSHIFT+KEY_F12 "@watch"

  // Uncomment to use:
  // KEY_LEFTMETA+KEY_RETURN "wezterm"
}
general {
  default master
  oneoff #false
  swallow #false
}
"#;

// TODO: #shrink2
#[cfg(feature = "macro")]
const MACRO_QUEUE_CAP: usize = 256;

mod config;
mod environ;
mod instance_lock;
#[cfg(feature = "macro")]
mod macro_runner;
#[cfg(not(debug_assertions))]
mod perms;
mod rel_mask;
mod uinput;

#[cfg(feature = "macro")]
struct MacroState {
    stop: Arc<AtomicBool>,
    handle: tokio::task::JoinHandle<()>,
    macro_type: config::MacroType,
    trigger_keybind: config::KeyBinding,
}

#[cfg(not(feature = "macro"))]
struct MacroState;

struct DeviceState {
    state_modifiers: AttributeSet<KeyCode>,
    state_keysyms: AttributeSet<KeyCode>,
    pressed_as: HashMap<KeyCode, KeyCode>,
    forwarded: AttributeSet<KeyCode>,
    allowed_rel: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RunMode {
    Active,
    RemapOnly,
    Bypassed,
}

impl DeviceState {
    fn new(device: &Device) -> DeviceState {
        let allowed_rel = rel_mask::allowed_rel_axes(device.supported_relative_axes());
        if let Err(e) = rel_mask::apply_kernel_rel_mask(device.as_raw_fd(), allowed_rel) {
            log::debug!(
                "EVIOCSMASK failed for '{}' ({e}), filtering REL events in userspace",
                device.name().unwrap_or("[unknown]")
            );
        }

        DeviceState {
            state_modifiers: AttributeSet::new(),
            state_keysyms: AttributeSet::new(),
            pressed_as: HashMap::new(),
            forwarded: AttributeSet::new(),
            allowed_rel,
        }
    }

    fn forwarded_keys(&self) -> impl Iterator<Item = KeyCode> + '_ {
        self.forwarded.iter().filter_map(|physical| self.pressed_as.get(&physical).copied())
    }
}

/// Simple Wayland Hotkey Daemon
#[derive(Parser)]
#[command(version, about, long_about = None)]
struct Args {
    /// Set a custom config file path. Debug builds only
    #[cfg(debug_assertions)]
    #[arg(short = 'c', long, value_name = "FILE")]
    config: Option<PathBuf>,

    /// Set a custom repeat cooldown duration in ms (minimum 1). Default is 250ms.
    #[arg(short = 'C', long, value_parser = clap::value_parser!(u64).range(1..))]
    cooldown: Option<u64>,

    /// Enable Debug Mode. Debug builds only
    #[cfg(debug_assertions)]
    #[arg(short, long)]
    debug: bool,

    /// Take a list of devices from the user
    #[arg(short = 'D', long, num_args = 0.., value_delimiter = '|')]
    devices: Vec<String>,

    /// Take a list of devices to ignore from the user
    #[arg(short = 'I', long = "ignore-devices", num_args = 0.., value_delimiter = '|')]
    ignore_devices: Vec<String>,

    /// Verify config
    #[arg(long = "verify-config")]
    verify_config: bool,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let args = Args::parse();
    let default_cooldown: u64 = 250;

    init_logger(&args);
    log::debug!("Logger initialized.");

    if args.verify_config {
        return run_verify_mode(&resolve_config_path(&args));
    }

    check_pkexec();

    let env = environ::Env::construct();
    log::debug!("Environment Aquired");

    let _instance_lock = instance_lock::acquire().map_err(|e| {
        log::error!("Could not start swhkdp: {e}");
        e
    })?;

    let config_file_path = resolve_config_path(&args);

    let load_config = || {
        log::debug!("Using config file path: {config_file_path:#?}");

        if !config_file_path.exists() {
            log::warn!("No config found at path: {config_file_path:#?}");
            if !create_default_config(&config_file_path) {
                log::warn!(
                    "Could not create {config_file_path:#?}; using the built-in default config. Create the file to customise hotkeys."
                );
                return config::load_from_str(DEFAULT_CONFIG)
                    .inspect_err(|e| log::error!("Built-in default config error: {e}"))
                    .ok();
            }
        }

        let content = read_config_content(&config_file_path)?;

        config::load_from_str(&content).inspect_err(|e| log::error!("Config Error: {e}")).ok()
    };

    let config = load_config().unwrap_or_else(|| exit(1));
    let mut modes = config.modes;
    let mut current_mode: usize = config.default_mode;
    let mut default_mode: usize = config.default_mode;
    let arg_add_devices = args.devices;
    let arg_ignore_devices = args.ignore_devices;

    let to_add =
        |dev: &Device| arg_add_devices.contains(&dev.name().unwrap_or("[unknown]").to_string());
    let to_ignore =
        |dev: &Device| arg_ignore_devices.contains(&dev.name().unwrap_or("[unknown]").to_string());

    let wanted = |dev: &Device| {
        !to_ignore(dev)
            && if arg_add_devices.is_empty() { check_device_is_supported(dev) } else { to_add(dev) }
    };

    let mut udev =
        AsyncMonitorSocket::new(MonitorBuilder::new()?.match_subsystem("input")?.listen()?)?;

    let supported_devices: Vec<(PathBuf, Device)> =
        evdev::enumerate().filter(|(_, dev)| wanted(dev)).collect();

    //printing all supported devices
    for (path, device) in supported_devices.iter() {
        log::info!("Supported device: {}", device.name().unwrap_or("[unknown]"));
        log::info!("Path: {}", path.to_str().unwrap());
    }

    if supported_devices.is_empty() {
        log::warn!("No supported device detected yet. Waiting for one to be connected");
    }

    log::debug!("Supported device(s) detected: {}", supported_devices.len());

    // TODO: #libissue
    // Apparently, having a single uinput device with keys, relative axes and switches
    // prevents some libraries to listen to these events. The easy fix is to have separate
    // virtual devices, one for keys and relative axes (`uinput_device`) and another one
    // just for switches (`uinput_switches_device`).
    let mut uinput_device = match uinput::create_uinput_device() {
        Ok(dev) => dev,
        Err(e) => {
            log::error!("Failed to create uinput device: {e:#?}");
            exit(1);
        }
    };

    let mut uinput_switches_device = match uinput::create_uinput_switches_device() {
        Ok(dev) => dev,
        Err(e) => {
            log::error!("Failed to create uinput switches device: {e:#?}");
            exit(1);
        }
    };

    let repeat_cooldown_duration: u64 = args.cooldown.unwrap_or(default_cooldown);

    let mut signals = Signals::new([
        SIGUSR1, SIGUSR2, SIGHUP, SIGABRT, SIGBUS, SIGCHLD, SIGCONT, SIGINT, SIGPIPE, SIGQUIT,
        SIGSYS, SIGTERM, SIGTRAP, SIGTSTP, SIGVTALRM, SIGXCPU, SIGXFSZ,
    ])?;

    let mut daemon_mode = RunMode::Active;
    let mut last_hotkey: Option<config::Hotkey> = None;
    let mut pending_release: bool = false;
    let mut active_macro: Option<MacroState> = None;
    let mut watching: Option<(config::KeyBinding, usize)> = None;
    #[cfg(feature = "macro")]
    let mut macro_keys_down = AttributeSet::new();
    let mut device_states = HashMap::new();
    let mut device_stream_map = StreamMap::new();

    for (path, mut device) in supported_devices.into_iter() {
        if let Err(e) = device.grab() {
            log::warn!("Could not grab device at '{}': {e}", path.display());
        }
        let path = match path.to_str() {
            Some(p) => p,
            None => {
                continue;
            }
        };
        let state = DeviceState::new(&device);
        match device.into_event_stream() {
            Ok(stream) => {
                device_states.insert(path.to_string(), state);
                device_stream_map.insert(path.to_string(), stream);
            }
            Err(e) => log::warn!("Could not listen to device at '{path}', skipping: {e}"),
        }
    }

    // The initial sleep duration is never read because last_hotkey is initialized to None
    let hotkey_repeat_timer = sleep(Duration::from_millis(0));
    tokio::pin!(hotkey_repeat_timer);

    // Only polled while watch mode is on
    let watch_timer = sleep(Duration::from_millis(0));
    tokio::pin!(watch_timer);

    // macro->loop channel (loop owns the device, no lock), pressure instead of dropping.
    // never drop macro events
    #[cfg(feature = "macro")]
    let (macro_emit_tx, mut macro_emit_rx) =
        tokio::sync::mpsc::channel::<Vec<evdev::InputEvent>>(MACRO_QUEUE_CAP);

    let socket_file_path = env.fetch_runtime_socket_path();
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<String>(IPC_QUEUE_CAP);
    tokio::spawn(ipc_sender(cmd_rx, socket_file_path));

    // Switch watch mode on. A macro as it touches most of the loop.
    // Drop a device and release any keys it was holding on the virtual output.
    macro_rules! remove_device {
        ($node:expr) => {{
            let node: &str = $node;
            cancel_armed_hotkey(&mut last_hotkey, &mut pending_release);
            if let Some(state) = device_states.remove(node) {
                let held_elsewhere: AttributeSet<KeyCode> =
                    device_states.values().flat_map(DeviceState::forwarded_keys).collect();
                let releases: Vec<_> = state
                    .forwarded_keys()
                    .filter(|key| !held_elsewhere.contains(*key))
                    .filter(|_key| {
                        #[cfg(feature = "macro")]
                        if macro_keys_down.contains(*_key) {
                            return false;
                        }
                        true
                    })
                    .map(|key| evdev::InputEvent::new(evdev::EventType::KEY.0, key.0, 0))
                    .collect();
                if !releases.is_empty() {
                    emit_or_warn(&mut uinput_device, &releases);
                }
            }
            let stream = device_stream_map.remove(node).expect("device not in stream_map");
            let name = stream.device().name().unwrap_or("[unknown]");
            log::info!("Device '{name}' at '{node}' removed");
        }};
    }

    macro_rules! start_watch_mode {
        ($trigger:expr) => {{
            cancel_armed_hotkey(&mut last_hotkey, &mut pending_release);
            stop_active_macro(&mut active_macro);
            #[cfg(feature = "macro")]
            {
                discard_macro_events(&mut macro_emit_rx);
                release_macro_keys(&mut uinput_device, &mut macro_keys_down);
            }
            release_held_device_keys(&mut uinput_device, &device_states);
            for state in device_states.values_mut() {
                state.forwarded = AttributeSet::new();
            }
            watching = Some($trigger);
            watch_timer.as_mut().reset(Instant::now() + WATCH_TIMEOUT);
            watch_notify(&cmd_tx, "Watch mode on: press keys, Esc to leave");
            log::info!("Watch mode on");
        }};
    }

    loop {
        select! {
            _ = &mut hotkey_repeat_timer, if daemon_mode == RunMode::Active && repeat_timer_active(last_hotkey.as_ref()) => {
                let hotkey = last_hotkey.clone().unwrap();
                let trigger = (hotkey.keybind.clone(), current_mode);
                let start_watch = dispatch_hotkey(hotkey.clone(), &cmd_tx, &modes, &mut current_mode, default_mode, &mut uinput_device, #[cfg(feature = "macro")] &macro_emit_tx, &mut active_macro);
                hotkey_repeat_timer.as_mut().reset(Instant::now() + Duration::from_millis(repeat_cooldown_duration));
                if start_watch {
                    start_watch_mode!(trigger);
                }
            }

            _ = &mut watch_timer, if watching.is_some() => {
                watching = None;
                stop_watch_mode(&mut uinput_device, &mut device_states, !modes[current_mode].options.swallow);
                watch_notify(&cmd_tx, "Watch mode off (timed out)");
                log::info!("Watch mode timed out");
            }

            //not fully in macro due to `select!` limitations
            Some(events) = macro_emit_next(
                #[cfg(feature = "macro")]
                &mut macro_emit_rx,
            ) => {
                #[cfg(not(feature = "macro"))]
                let _ = events;
                #[cfg(feature = "macro")]
                if daemon_mode == RunMode::Active {
                    track_macro_keys(&mut macro_keys_down, &events);
                    emit_or_warn(&mut uinput_device, &events);
                }
            }

            Some(signal) = signals.next() => {
                match signal {
                    SIGUSR1 => {
                        if watching.take().is_some() {
                            stop_watch_mode(&mut uinput_device, &mut device_states, !modes[current_mode].options.swallow);
                        }
                        cancel_armed_hotkey(&mut last_hotkey, &mut pending_release);
                        stop_active_macro(&mut active_macro);
                        #[cfg(feature = "macro")]
                        {
                            discard_macro_events(&mut macro_emit_rx);
                            release_macro_keys(&mut uinput_device, &mut macro_keys_down);
                        }
                        if daemon_mode == RunMode::Bypassed {
                            grab_devices(&mut device_stream_map);
                        }
                        daemon_mode = RunMode::RemapOnly;
                        log::info!("Paused hotkeys and macros; remapping is still active");
                    }

                    SIGUSR2 | SIGCONT => {
                        if daemon_mode == RunMode::Bypassed {
                            grab_devices(&mut device_stream_map);
                        }
                        daemon_mode = RunMode::Active;
                        log::info!("Resumed hotkeys and macros");
                    }

                    SIGTSTP => {
                        watching = None;
                        cancel_armed_hotkey(&mut last_hotkey, &mut pending_release);
                        stop_active_macro(&mut active_macro);
                        #[cfg(feature = "macro")]
                        {
                            discard_macro_events(&mut macro_emit_rx);
                            release_macro_keys(&mut uinput_device, &mut macro_keys_down);
                        }
                        release_held_device_keys(&mut uinput_device, &device_states);
                        clear_held_device_keys(&mut device_states);
                        ungrab_devices(&mut device_stream_map);
                        daemon_mode = RunMode::Bypassed;
                        log::info!("Bypassing remapping and hotkeys");
                    }

                    SIGHUP => {
                        let Some(config) = load_config() else {
                            log::warn!("Config reload failed; keeping the current config");
                            continue;
                        };
                        cancel_armed_hotkey(&mut last_hotkey, &mut pending_release);
                        modes = config.modes;
                        default_mode = config.default_mode;
                        current_mode = config.default_mode;
                        if watching.take().is_some() {
                            stop_watch_mode(&mut uinput_device, &mut device_states, !modes[current_mode].options.swallow);
                        }
                        log::info!("Config reloaded");
                    }

                    SIGINT => {
                        ungrab_devices(&mut device_stream_map);
                        log::warn!("Received SIGINT signal, exiting...");
                        exit(1);
                    }

                    _ => {
                        ungrab_devices(&mut device_stream_map);
                        log::warn!("Received signal: {signal:#?}");
                        log::warn!("Exiting...");
                        exit(1);
                    }
                }
            }

            Some(Ok(event)) = udev.next() => {
                if !event.is_initialized() {
                    log::warn!("Received udev event with uninitialized device.");
                }

                let node = match event.devnode() {
                    None => { continue; },
                    Some(node) => {
                        match node.to_str() {
                            None => { continue; },
                            Some(node) => node,
                        }
                    },
                };

                match event.event_type() {
                    EventType::Add => {
                        if device_stream_map.contains_key(node) {
                            continue;
                        }
                        let mut device = match Device::open(node) {
                            Err(e) => {
                                log::error!("Could not open evdev device at {node}: {e}");
                                continue;
                            },
                            Ok(device) => device
                        };
                        if wanted(&device) {
                            let name = device.name().unwrap_or("[unknown]").to_owned();
                            log::info!("Device '{name}' at '{node}' added.");
                            if daemon_mode != RunMode::Bypassed
                                && let Err(e) = device.grab()
                            {
                                log::warn!("Could not grab device '{name}' at '{node}': {e}");
                            }
                            let state = DeviceState::new(&device);
                            match device.into_event_stream() {
                                Ok(stream) => {
                                    device_states.insert(node.to_string(), state);
                                    device_stream_map.insert(node.to_string(), stream);
                                }
                                Err(e) => log::warn!("Could not listen to device '{name}' at '{node}', skipping: {e}"),
                            }
                        }
                    }
                    EventType::Remove => {
                        if device_stream_map.contains_key(node) {
                            remove_device!(node);
                        }
                    }
                    _ => {
                        log::debug!("Ignored udev event of type: {:?}", event.event_type());
                    }
                }
            }

            Some((node, event)) = device_stream_map.next() => {
                let mut event = match event {
                    Ok(event) => event,
                    Err(e) => {
                        log::warn!("Read error on device at '{node}', dropping it: {e}");
                        remove_device!(&node);
                        continue;
                    }
                };
                if daemon_mode == RunMode::Bypassed {
                    continue;
                }
                #[cfg(feature = "macro")]
                if let Some(ref state) = active_macro && state.handle.is_finished() {
                    active_macro = None;
                }

                let device_state = &mut device_states.get_mut(&node).expect("device not in states map");
                let physical_code = event.code();
                let key = match event.destructure() {
                    EventSummary::Key(_, keycode, value) => {
                        let remap_mode = watching.as_ref().map_or(current_mode, |(_, mode)| *mode);
                        let current = || modes[remap_mode].remaps.get(&keycode).copied().unwrap_or(keycode);
                        let mapped = match value {
                            1 => {
                                let mapped = current();
                                device_state.pressed_as.insert(keycode, mapped);
                                mapped
                            }
                            0 => device_state.pressed_as.remove(&keycode).unwrap_or_else(current),
                            _ => device_state.pressed_as.get(&keycode).copied().unwrap_or_else(current),
                        };
                        if mapped != keycode {
                            event = evdev::InputEvent::new(event.event_type().0, mapped.0, value);
                        }
                        mapped
                    },
                    EventSummary::Switch(..) => {
                        emit_or_warn(&mut uinput_switches_device, &[event]);
                        continue
                    }
                    EventSummary::RelativeAxis(_, rlcode, _) => {
                        if rel_mask::is_allowed(device_state.allowed_rel, rlcode) {
                            emit_or_warn(&mut uinput_device, &[event]);
                        }
                        continue
                    }
                    _ => {
                        emit_or_warn(&mut uinput_device, &[event]);
                        continue
                    }
                };
                log::debug!("Key: {key:#?}");

                if let Some((trigger, _)) = watching.as_ref() {
                    let is_modifier = config::ALLOWED_MODIFIERS.contains(&key);
                    match event.value() {
                        1 if is_modifier => device_state.state_modifiers.insert(key),
                        1 => device_state.state_keysyms.insert(key),
                        0 if is_modifier => device_state.state_modifiers.remove(key),
                        0 => device_state.state_keysyms.remove(key),
                        _ => {}
                    }
                    if event.value() != 1 {
                        continue;
                    }
                    let (held_modifiers, held_keysyms) = held_keys(&device_states);
                    let leave = physical_code == KeyCode::KEY_ESC.code()
                        || ((key == trigger.keysym || trigger.modifiers.contains(&key))
                            && keybind_armed(
                                trigger,
                                &held_modifiers,
                                &held_keysyms,
                                held_modifiers.iter().count(),
                            ));
                    if leave {
                        watching = None;
                        stop_watch_mode(&mut uinput_device, &mut device_states, !modes[current_mode].options.swallow);
                        watch_notify(&cmd_tx, "Watch mode off");
                        log::info!("Watch mode off");
                    } else {
                        let physical = KeyCode::new(physical_code);
                        match modes[current_mode].remaps.get(&physical) {
                            Some(shown) if *shown != physical => {
                                watch_notify(&cmd_tx, &format!("{physical:?} (remapped to {shown:?})"));
                            }
                            _ => watch_notify(&cmd_tx, &format!("{physical:?}")),
                        }
                    }
                    continue;
                }

                let mut start_watch: Option<(config::KeyBinding, usize)> = None;
                let mut cancelled_keysym = None;
                match event.value() {
                    // Key press
                    1 => {
                        #[cfg(feature = "macro")]
                        if let Some(ref state) = active_macro
                            && matches!(state.macro_type, config::MacroType::Endless)
                            && key == KeyCode::KEY_ESC
                        {
                            state.stop.store(true, Ordering::Relaxed);
                            continue;
                        }

                        if config::ALLOWED_MODIFIERS.contains(&key) {
                            device_state.state_modifiers.insert(key);
                        } else {
                            device_state.state_keysyms.insert(key);
                        }
                    }

                    // Key release
                    0 => {
                        #[cfg(feature = "macro")]
                        if let Some(ref state) = active_macro
                            && matches!(state.macro_type, config::MacroType::Hold)
                        {
                            let is_trigger_key = key == state.trigger_keybind.keysym
                                || state.trigger_keybind.modifiers.contains(&key);
                            if is_trigger_key {
                                state.stop.store(true, Ordering::Relaxed);
                            }
                        }

                        // Fire an on-release binding only for its main key. Releasing
                        // one of its modifiers cancels the broken chord.
                        if config::ALLOWED_MODIFIERS.contains(&key) {
                            if let Some(hotkey) = &last_hotkey && hotkey.modifiers().contains(&key) {
                                    let keysym = hotkey.keysym();
                                    last_hotkey = None;
                                    pending_release = false;
                                    cancelled_keysym = Some(keysym);
                            }
                            device_state.state_modifiers.remove(key);
                        } else if device_state.state_keysyms.contains(key) {
                            if let Some(hotkey) = &last_hotkey && key == hotkey.keysym() {
                                    let should_fire = pending_release;
                                    pending_release = false;
                                    let hotkey = last_hotkey.take();
                                    if should_fire && let Some(hotkey) = hotkey {
                                        let trigger = (hotkey.keybind.clone(), current_mode);
                                        if dispatch_hotkey(hotkey, &cmd_tx, &modes, &mut current_mode, default_mode, &mut uinput_device, #[cfg(feature = "macro")] &macro_emit_tx, &mut active_macro) {
                                            start_watch = Some(trigger);
                                        }
                                    }
                            }
                            device_state.state_keysyms.remove(key);
                        }
                    }
                    _ => {}
                }
                if let Some(keysym) = cancelled_keysym {
                    for state in device_states.values_mut() {
                        state.state_keysyms.remove(keysym);
                    }
                }

                let (held_modifiers, held_keysyms) = held_keys(&device_states);
                let held_modifiers_count = held_modifiers.iter().count();
                let device_state = device_states.get_mut(&node).expect("device not in states map");

                let (event_in_hotkeys, any_possible) = modes[current_mode].hotkeys.iter().fold(
                    (false, false),
                    |(eih, ap), hotkey| {
                        (
                            eih || event_consumed(
                                hotkey,
                                &held_modifiers,
                                held_modifiers_count,
                                event.code(),
                            ),
                            ap || hotkey.keybind.modifiers.len() == held_modifiers_count,
                        )
                    },
                );

                // Don't forward keys to virtual device when macro is running.
                let forward = active_macro.is_none()
                    && match event.value() {
                        // Only emit a press to virtual device when swallow option is off
                        // and it's not from a valid hotkey
                        1 => {
                            daemon_mode == RunMode::RemapOnly
                                || (!modes[current_mode].options.swallow && !event_in_hotkeys)
                        }
                        // Repeats and the release follow what was done with the press.
                        _ => device_state.forwarded.contains(KeyCode::new(physical_code)),
                    };
                match event.value() {
                    1 if forward => device_state.forwarded.insert(KeyCode::new(physical_code)),
                    0 | 1 => device_state.forwarded.remove(KeyCode::new(physical_code)),
                    _ => {}
                }
                if forward {
                    emit_or_warn(&mut uinput_device, &[event]);
                }

                if let Some(trigger) = start_watch {
                    start_watch_mode!(trigger);
                    continue;
                }

                if event.value() != 1 || daemon_mode == RunMode::RemapOnly || !any_possible || last_hotkey.is_some() || active_macro.is_some() {
                    continue;
                }

                log::debug!("state_modifiers: {held_modifiers:#?}");
                log::debug!("state_keysyms: {held_keysyms:#?}");

                for hotkey in modes[current_mode]
                    .hotkeys
                    .iter()
                    .filter(|hotkey| hotkey.keybind.modifiers.len() == held_modifiers_count)
                {
                    if hotkey_armed(hotkey, &held_modifiers, &held_keysyms, held_modifiers_count) {
                        last_hotkey = Some(hotkey.clone());
                        if pending_release { break; }
                        if hotkey.is_on_release() {
                            pending_release = true;
                            break;
                        }
                        let trigger_mode = current_mode;
                        let fired_watch = dispatch_hotkey(hotkey.clone(), &cmd_tx, &modes, &mut current_mode, default_mode, &mut uinput_device, #[cfg(feature = "macro")] &macro_emit_tx, &mut active_macro);
                        hotkey_repeat_timer.as_mut().reset(Instant::now() + Duration::from_millis(repeat_cooldown_duration));
                        if fired_watch {
                            start_watch = Some((hotkey.keybind.clone(), trigger_mode));
                            break;
                        }
                        continue;
                    }
                }
                if let Some(trigger) = start_watch {
                    start_watch_mode!(trigger);
                }
            }
        }
    }
}

async fn socket_write(command: &str, socket_path: PathBuf) -> Result<(), Box<dyn Error>> {
    let mut stream = UnixStream::connect(socket_path).await?;
    stream.write_all(command.as_bytes()).await?;
    Ok(())
}

// Sends que to swhks one at a time,
async fn ipc_sender(mut rx: tokio::sync::mpsc::Receiver<String>, socket_path: PathBuf) {
    while let Some(cmd) = rx.recv().await {
        if let Err(e) = socket_write(&cmd, socket_path.clone()).await {
            log::error!("Failed to send command to swhks through IPC.");
            log::error!("Please make sure that swhks is running.");
            log::error!("Err: {e:#?}");
        }
    }
    log::debug!("IPC sender stopped (all senders dropped).");
}

// `select!` workaround
#[cfg(feature = "macro")]
async fn macro_emit_next(
    rx: &mut tokio::sync::mpsc::Receiver<Vec<evdev::InputEvent>>,
) -> Option<Vec<evdev::InputEvent>> {
    rx.recv().await
}

#[cfg(not(feature = "macro"))]
async fn macro_emit_next() -> Option<Vec<evdev::InputEvent>> {
    std::future::pending().await
}

// Had to deal with a few glitchy devices, fail to write shouldn't be fatal. Just logged
// and dropped to keep daemon alive instead of abort.
fn emit_or_warn(dev: &mut evdev::uinput::VirtualDevice, events: &[evdev::InputEvent]) {
    if let Err(e) = dev.emit(events) {
        log::warn!("uinput emit failed (dropped {} event(s)): {e}", events.len());
    }
}

fn cancel_armed_hotkey(last_hotkey: &mut Option<Hotkey>, pending_release: &mut bool) {
    *last_hotkey = None;
    *pending_release = false;
}

#[cfg(feature = "macro")]
fn stop_active_macro(active_macro: &mut Option<MacroState>) {
    if let Some(state) = active_macro.take() {
        state.stop.store(true, Ordering::Relaxed);
        state.handle.abort();
    }
}

#[cfg(not(feature = "macro"))]
fn stop_active_macro(active_macro: &mut Option<MacroState>) {
    *active_macro = None;
}

fn grab_devices(streams: &mut StreamMap<String, evdev::EventStream>) {
    for (path, stream) in streams.iter_mut() {
        if let Err(e) = stream.device_mut().grab() {
            log::warn!("Could not grab input device at '{path}': {e}");
        }
    }
}

fn ungrab_devices(streams: &mut StreamMap<String, evdev::EventStream>) {
    for (path, stream) in streams.iter_mut() {
        if let Err(e) = stream.device_mut().ungrab() {
            log::warn!("Could not ungrab input device at '{path}': {e}");
        }
    }
}

fn release_held_device_keys(
    uinput: &mut evdev::uinput::VirtualDevice,
    states: &HashMap<String, DeviceState>,
) {
    let releases: Vec<_> = states
        .values()
        .flat_map(DeviceState::forwarded_keys)
        .map(|key| evdev::InputEvent::new(evdev::EventType::KEY.0, key.0, 0))
        .collect();
    if !releases.is_empty() {
        emit_or_warn(uinput, &releases);
    }
}

fn held_keys(
    states: &HashMap<String, DeviceState>,
) -> (AttributeSet<KeyCode>, AttributeSet<KeyCode>) {
    (
        states.values().flat_map(|state| state.state_modifiers.iter()).collect(),
        states.values().flat_map(|state| state.state_keysyms.iter()).collect(),
    )
}

fn clear_held_device_keys(states: &mut HashMap<String, DeviceState>) {
    for state in states.values_mut() {
        state.state_modifiers = AttributeSet::new();
        state.state_keysyms = AttributeSet::new();
        state.pressed_as.clear();
        state.forwarded = AttributeSet::new();
    }
}

#[cfg(feature = "macro")]
fn track_macro_keys(keys_down: &mut AttributeSet<KeyCode>, events: &[evdev::InputEvent]) {
    for event in events {
        if let EventSummary::Key(_, key, value) = event.destructure() {
            match value {
                0 => keys_down.remove(key),
                1 => keys_down.insert(key),
                _ => {}
            }
        }
    }
}

#[cfg(feature = "macro")]
fn discard_macro_events(rx: &mut tokio::sync::mpsc::Receiver<Vec<evdev::InputEvent>>) {
    while rx.try_recv().is_ok() {}
}

#[cfg(feature = "macro")]
fn release_macro_keys(
    uinput: &mut evdev::uinput::VirtualDevice,
    keys_down: &mut AttributeSet<KeyCode>,
) {
    let releases: Vec<_> = keys_down
        .iter()
        .map(|key| evdev::InputEvent::new(evdev::EventType::KEY.0, key.0, 0))
        .collect();
    if !releases.is_empty() {
        emit_or_warn(uinput, &releases);
    }
    *keys_down = AttributeSet::new();
}

pub fn check_pkexec() {
    if !Uid::current().is_root() {
        log::error!("swhkdp must be started via pkexec.");
        log::error!("Consider using `pkexec swhkdp ...`");
        exit(1);
    }
}

pub fn check_device_is_supported(device: &Device) -> bool {
    if device.supported_events().contains(evdev::EventType::KEY)
        && !device.supported_events().contains(evdev::EventType::FORCEFEEDBACK)
        && !device.supported_keys().is_some_and(|keys| keys.contains(KeyCode::BTN_TOUCH))
    {
        if device.name() == Some("swhkdp virtual output") {
            return false;
        }
        log::debug!("Device: {}", device.name().unwrap_or("Unknown device name"),);
        log::debug!("Supported Events: {:?}", device.supported_events());
        true
    } else {
        log::debug!("Other: {}", device.name().unwrap_or("Unknown device name"),);
        false
    }
}

pub fn create_default_config(config_file_path: &Path) -> bool {
    use std::os::unix::fs::OpenOptionsExt;

    #[cfg(not(debug_assertions))]
    if !perms::chain_is_root_write_only(config_file_path) {
        log::error!(
            "Refusing to create config {}: its directory chain must be owned by root and writable only by root",
            config_file_path.display()
        );
        return false;
    }

    let mut file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(config_file_path)
    {
        Ok(file) => file,
        Err(err) => {
            log::error!("Error creating config file: {err}");
            return false;
        }
    };
    if let Err(err) = file.write_all(DEFAULT_CONFIG.as_bytes()) {
        log::error!("Error writing default config to {}: {err}", config_file_path.display());
        // create_new guarantees this attempt made the file, so a partial one is ours to remove
        drop(file);
        if let Err(err) = fs::remove_file(config_file_path) {
            log::error!("Could not remove partial config {}: {err}", config_file_path.display());
        }
        return false;
    }
    log::debug!("Created default swhkdp config at: {config_file_path:#?}");
    true
}

fn resolve_config_path(args: &Args) -> PathBuf {
    #[cfg(debug_assertions)]
    if let Some(path) = args.config.as_ref() {
        return path.clone();
    }
    #[cfg(not(debug_assertions))]
    let _ = args;
    PathBuf::from(RELEASE_CONFIG_PATH)
}

fn read_config_content(config_file_path: &Path) -> Option<String> {
    #[cfg(not(debug_assertions))]
    if !perms::chain_is_root_write_only(config_file_path) {
        log::error!(
            "Refusing config {}: its directory chain must be owned by root and writable only by root",
            config_file_path.display()
        );
        return None;
    }

    let mut file = match fs::File::open(config_file_path) {
        Ok(file) => file,
        Err(e) => {
            log::error!("Failed to open config {}: {e}", config_file_path.display());
            return None;
        }
    };

    #[cfg(not(debug_assertions))]
    {
        let st = match nix::sys::stat::fstat(&file) {
            Ok(st) => st,
            Err(e) => {
                log::error!("Failed to stat config {}: {e}", config_file_path.display());
                return None;
            }
        };
        if !perms::root_write_only(st.st_uid, st.st_mode as u32) {
            log::error!(
                "Refusing config {}: must be owned by root and writable only by root",
                config_file_path.display()
            );
            return None;
        }
    }

    let mut content = String::new();
    if let Err(e) = file.read_to_string(&mut content) {
        log::error!("Failed to read config {}: {e}", config_file_path.display());
        return None;
    }
    Some(content)
}

fn hotkey_armed(
    hotkey: &config::Hotkey,
    state_modifiers: &AttributeSet<KeyCode>,
    state_keysyms: &AttributeSet<KeyCode>,
    state_modifiers_count: usize,
) -> bool {
    keybind_armed(&hotkey.keybind, state_modifiers, state_keysyms, state_modifiers_count)
}

fn keybind_armed(
    keybind: &config::KeyBinding,
    state_modifiers: &AttributeSet<KeyCode>,
    state_keysyms: &AttributeSet<KeyCode>,
    state_modifiers_count: usize,
) -> bool {
    keybind.modifiers.len() == state_modifiers_count
        && state_modifiers.iter().all(|m| keybind.modifiers.contains(&m))
        && state_keysyms.contains(keybind.keysym)
}

fn event_consumed(
    hotkey: &config::Hotkey,
    state_modifiers: &AttributeSet<KeyCode>,
    state_modifiers_count: usize,
    event_code: u16,
) -> bool {
    hotkey.keybind.keysym.code() == event_code
        && state_modifiers.iter().all(|m| hotkey.keybind.modifiers.contains(&m))
        && state_modifiers_count == hotkey.keybind.modifiers.len()
        && !hotkey.is_send()
}

fn repeat_timer_active(last_hotkey: Option<&config::Hotkey>) -> bool {
    last_hotkey.is_some_and(|hotkey| !hotkey.keybind.on_release)
}

#[cfg_attr(feature = "macro", allow(clippy::too_many_arguments))]
fn dispatch_hotkey(
    hotkey: Hotkey,
    cmd_tx: &tokio::sync::mpsc::Sender<String>,
    modes: &[config::Mode],
    current_mode: &mut usize,
    default_mode: usize,
    uinput: &mut evdev::uinput::VirtualDevice,
    #[cfg(feature = "macro")] macro_emit_tx: &tokio::sync::mpsc::Sender<Vec<evdev::InputEvent>>,
    active_macro: &mut Option<MacroState>,
) -> bool {
    let mut start_watch = false;
    log::debug!("Hotkey pressed: {hotkey:#?}");
    #[cfg(not(feature = "macro"))]
    let _ = (active_macro, uinput);
    if modes[*current_mode].options.oneoff {
        *current_mode = default_mode;
    }

    match hotkey.action {
        config::HotkeyAction::Shell(command) => {
            let mut commands_to_send = String::new();
            if command.contains('@') {
                let commands = command.split("&&").map(|s| s.trim()).collect::<Vec<_>>();
                for cmd in commands {
                    let mut words = cmd.split_whitespace();
                    let Some(statement) = words.next() else {
                        log::warn!("Ignoring empty command segment in hotkey action: {command:?}");
                        continue;
                    };
                    match statement {
                        config::MODE_ENTER_STATEMENT => {
                            let Some(enter_mode) = words.next() else {
                                log::warn!(
                                    "Ignoring @enter without a mode in hotkey action: {command:?}"
                                );
                                continue;
                            };
                            if enter_mode == "default" {
                                *current_mode = default_mode;
                                log::info!(
                                    "Switching to default mode: {}",
                                    modes[*current_mode].name
                                );
                            } else {
                                let mut found = false;
                                for (i, mode) in modes.iter().enumerate() {
                                    if mode.name == enter_mode {
                                        *current_mode = i;
                                        found = true;
                                        break;
                                    }
                                }
                                if found {
                                    log::info!("Switching to mode: {}", modes[*current_mode].name);
                                } else {
                                    log::warn!("Mode not found: {enter_mode}");
                                }
                            }
                        }
                        config::WATCH_STATEMENT => start_watch = true,
                        _ => commands_to_send.push_str(format!("{cmd} &&").as_str()),
                    }
                }
            } else {
                commands_to_send = command.to_string();
            }
            if commands_to_send.ends_with(" &&") {
                commands_to_send = commands_to_send.strip_suffix(" &&").unwrap().to_string();
            }
            if !commands_to_send.is_empty() {
                match cmd_tx.try_send(commands_to_send) {
                    Ok(()) => {}
                    Err(tokio::sync::mpsc::error::TrySendError::Full(cmd)) => {
                        log::warn!("swhks command queue full ({IPC_QUEUE_CAP}); dropping: {cmd:?}");
                    }
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(cmd)) => {
                        log::error!("swhks command queue closed; dropping: {cmd:?}");
                    }
                }
            }
        }

        #[cfg(feature = "macro")]
        config::HotkeyAction::Macro(macro_def) => {
            if let Some(state) = active_macro.as_ref() {
                state.stop.store(true, Ordering::Relaxed);
            }

            for &modifier in &hotkey.keybind.modifiers {
                emit_or_warn(
                    uinput,
                    &[evdev::InputEvent::new(evdev::EventType::KEY.0, modifier.0, 0)],
                );
            }
            if hotkey.keybind.send {
                emit_or_warn(
                    uinput,
                    &[evdev::InputEvent::new(evdev::EventType::KEY.0, hotkey.keybind.keysym.0, 0)],
                );
            }

            let macro_type = macro_def.macro_type;
            let trigger_keybind = hotkey.keybind.clone();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_clone = stop.clone();
            let emit_tx = macro_emit_tx.clone();

            let handle = tokio::spawn(async move {
                macro_runner::run_macro(macro_def, emit_tx, stop_clone).await;
            });

            *active_macro = Some(MacroState { stop, handle, macro_type, trigger_keybind });
        }
    }
    start_watch
}

fn stop_watch_mode(
    uinput: &mut evdev::uinput::VirtualDevice,
    states: &mut HashMap<String, DeviceState>,
    restore_modifiers: bool,
) {
    let mut presses = Vec::new();
    for state in states.values_mut() {
        if restore_modifiers {
            for key in state.state_modifiers.iter() {
                presses.push(evdev::InputEvent::new(evdev::EventType::KEY.0, key.0, 1));
            }
            // The physical keys behind those modifiers get their release forwarded.
            for (physical, key) in &state.pressed_as {
                if state.state_modifiers.contains(*key) {
                    state.forwarded.insert(*physical);
                }
            }
        }
        state.state_keysyms = AttributeSet::new();
    }
    if !presses.is_empty() {
        emit_or_warn(uinput, &presses);
    }
}

fn watch_notify(cmd_tx: &tokio::sync::mpsc::Sender<String>, message: &str) {
    // if evdev breaks the msg type, add extra checker here
    let command = format!(
        "notify-send -a swhkdp -t 3000 -h string:x-canonical-private-synchronous:swhkdp-watch 'swhkdp watch' '{message}'"
    );
    if let Err(e) = cmd_tx.try_send(command) {
        log::warn!("Could not send watch notification to swhks: {e}");
    }
}

#[cfg(debug_assertions)]
fn init_logger(args: &Args) {
    let default = if args.debug { "debug" } else { "info" };
    env_logger::Builder::from_env(env_logger::Env::default().filter_or("RUST_LOG", default)).init();
}

#[cfg(not(debug_assertions))]
fn init_logger(_args: &Args) {
    env_logger::Builder::new()
        .filter_level(log::LevelFilter::Off)
        .filter_module(env!("CARGO_CRATE_NAME"), log::LevelFilter::Info)
        .init();
}

fn run_verify_mode(config_file_path: &Path) -> Result<(), Box<dyn Error>> {
    if !config_file_path.exists() {
        log::info!("Error: Config file not found at: {}", config_file_path.display());
        exit(1);
    }
    match config::load(config_file_path) {
        Ok(cfg) => {
            log::info!("Config file is valid: {}", config_file_path.display());
            log::info!("Modes: {}", cfg.modes.len());
            for (i, mode) in cfg.modes.iter().enumerate() {
                let default_marker = if i == cfg.default_mode { " (default)" } else { "" };
                log::info!(
                    "  - {}{}: {} hotkeys, {} remaps",
                    mode.name,
                    default_marker,
                    mode.hotkeys.len(),
                    mode.remaps.len(),
                );
            }
            Ok(())
        }
        Err(e) => {
            log::error!("Error: Invalid config file: {}", config_file_path.display());
            log::error!("{e}");
            exit(1);
        }
    }
}

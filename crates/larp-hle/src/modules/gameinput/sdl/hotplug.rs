//! Pads plugged in after the start, under Wine in a network namespace of
//! its own (`unshare -n`, a sandbox without network).
//!
//! Every pad reaches us through Wine's `winebus.sys`, whichever source reads
//! it (SDL3.dll's HID and XInput drivers, or XInput itself). On Linux,
//! winebus learns of new pads from the host's SDL or from udev, and both
//! hear of them from udev's netlink socket. That socket belongs to the
//! host's network namespace: in a namespace of its own Wine sees the pads
//! there at the start and no other, so a pad plugged in later, or one that
//! sleeps and wakes, never comes. `SDL_JOYSTICK_DISABLE_UDEV` in Wine's
//! environment has SDL watch `/dev/input` instead, which does reach it.
//!
//! The environment winebus has is the one Wine started with: nothing here
//! can change it. This says so in the log, once, at the start.

/// The variable that has SDL watch `/dev/input` instead of udev; SDL only
/// asks whether it is set.
const DISABLE_UDEV: &str = "SDL_JOYSTICK_DISABLE_UDEV";
/// The network devices of Wine's namespace, through Wine's `Z:` drive.
const NET_DEV: &str = r"Z:\proc\net\dev";

/// Warns when pads plugged in after the start will not reach us.
pub(super) fn check() {
    if !larp_gpu::on_wine() {
        return;
    }
    let disabled = std::env::var_os(DISABLE_UDEV).is_some();
    let net_dev = std::fs::read_to_string(NET_DEV).ok();
    if blind(net_dev.as_deref(), disabled) {
        tracing::warn!(
            "host pads: Wine runs in a network namespace of its own, where udev's word of a new pad \
             does not reach it: a pad plugged in or woken after the start is not seen. Start Wine \
             with {DISABLE_UDEV}=1 in its environment"
        );
    }
}

/// Whether udev's word of new pads cannot reach Wine and nothing stands in
/// for it: `/proc/net/dev` read (`net_dev`) lists no network device but
/// loopback, and SDL is not told to watch `/dev/input`.
fn blind(net_dev: Option<&str>, disable_udev: bool) -> bool {
    !disable_udev && net_dev.is_some_and(isolated)
}

/// Whether `/proc/net/dev` lists no network device but loopback, as in a
/// namespace `unshare -n` made. Its two header lines name no device; each
/// line after names one before a colon.
fn isolated(net_dev: &str) -> bool {
    let devices: Vec<&str> = net_dev
        .lines()
        .skip(2)
        .filter_map(|line| Some(line.split_once(':')?.0.trim()))
        .collect();
    // An empty or unreadable list says nothing either way.
    !devices.is_empty() && devices.iter().all(|&name| name == "lo")
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = "Inter-|   Receive                                                |  Transmit\n \
         face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n";

    fn net_dev(devices: &[&str]) -> String {
        let mut text = HEADER.to_owned();
        for name in devices {
            text += &format!(
                "{name:>6}:       0       0    0    0    0     0          0         0        0       0    0    0    0     0       0          0\n"
            );
        }
        text
    }

    #[test]
    fn a_namespace_with_only_loopback_is_isolated() {
        assert!(isolated(&net_dev(&["lo"])));
    }

    #[test]
    fn the_hosts_namespace_is_not() {
        assert!(!isolated(&net_dev(&["lo", "enp5s0", "wlan0"])));
        assert!(!isolated(&net_dev(&["wlan0"])));
    }

    #[test]
    fn a_list_naming_no_device_says_nothing() {
        assert!(!isolated(HEADER));
        assert!(!isolated(""));
    }

    #[test]
    fn isolated_without_the_variable_is_blind() {
        assert!(blind(Some(&net_dev(&["lo"])), false));
    }

    #[test]
    fn the_variable_lets_sdl_watch_dev_input() {
        assert!(!blind(Some(&net_dev(&["lo"])), true));
    }

    #[test]
    fn the_hosts_namespace_or_no_proc_is_not_blind() {
        assert!(!blind(Some(&net_dev(&["lo", "eth0"])), false));
        assert!(!blind(None, false));
    }
}

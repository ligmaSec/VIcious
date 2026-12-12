//! The maker of the card the game plays on, for the features one maker's
//! cards alone have (`larp_game::settings::Vendor`): the PCI vendor ID of
//! the adapter the host device was made on, as DXGI describes it
//! (`DXGI_ADAPTER_DESC1::VendorId`), not the presence of a maker's driver
//! DLLs (under Proton dxvk-nvapi and NGX can be put into any prefix). Under
//! Proton it is the Vulkan device's own ID, which DXVK reports as it is
//! unless told to spoof one (`dxgi.customVendorId`).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

/// The adapter's PCI vendor ID; [`UNKNOWN`] until the host device is made.
static HOST: AtomicU32 = AtomicU32::new(UNKNOWN);
const UNKNOWN: u32 = u32::MAX;

/// The host device was made on an adapter of PCI vendor `id`.
pub(crate) fn set_host(id: u32) {
    if HOST.swap(id, Relaxed) != id {
        tracing::info!(
            vendor = format_args!("{id:#06x}"),
            show_all = show_all(),
            "host device: the adapter's maker; the settings menu offers one maker's features on its cards alone \
             unless LARP_SHOW_ALL_VENDOR_FEATURES=1"
        );
    }
}

/// The PCI vendor ID of the adapter the host device was made on; `None`
/// before it is made (or where its adapter could not be described).
pub fn host() -> Option<u32> {
    Some(HOST.load(Relaxed)).filter(|&id| id != UNKNOWN)
}

/// `LARP_SHOW_ALL_VENDOR_FEATURES=1` (launcher `SHOW_ALL_VENDOR_FEATURES`,
/// `options.ini` `show_all_vendor_features`): the settings menu offers
/// every maker's features on any card.
pub fn show_all() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("LARP_SHOW_ALL_VENDOR_FEATURES")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes"))
    })
}

/// Whether NVIDIA's features (NVAPI's low latency mode) are tried in this
/// run: on an NVIDIA card, with every maker's features shown, or while the
/// card is not known yet (nothing is held back before the host device is
/// made).
pub fn nvidia_features() -> bool {
    nvidia_features_on(host(), show_all())
}

fn nvidia_features_on(host: Option<u32>, show_all: bool) -> bool {
    show_all || host.is_none_or(|id| id == NVIDIA)
}

/// NVIDIA's PCI vendor ID.
const NVIDIA: u32 = 0x10DE;

#[cfg(test)]
mod tests {
    use super::nvidia_features_on;

    #[test]
    fn nvidia_features_are_tried_on_nvidia_cards_alone_unless_all_are_shown() {
        assert!(nvidia_features_on(Some(0x10DE), false));
        assert!(!nvidia_features_on(Some(0x1002), false), "AMD");
        assert!(!nvidia_features_on(Some(0x8086), false), "Intel");
        assert!(nvidia_features_on(Some(0x1002), true), "LARP_SHOW_ALL_VENDOR_FEATURES=1");
        assert!(nvidia_features_on(None, false), "no card known yet");
    }
}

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

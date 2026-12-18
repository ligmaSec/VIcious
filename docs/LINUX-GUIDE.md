# Linux Setup & Feature Guide

Detailed Linux/Proton guide for **VIcious** covering controllers, HDR10, AMD RADV, NVIDIA, native `d3dcompiler_47.dll`, Steam Game Mode, and build management. For the complete switch reference, see [docs/OPTIONS.md](OPTIONS.md). For native Windows 10/11, see [docs/WINDOWS-GUIDE.md](WINDOWS-GUIDE.md).

---

## Prebuilt Linux Release Quick Start

If you downloaded **`VIcious-v0.1.0-linux-x64.tar.gz`** from Releases, you do **not** need Rust, LLVM, `xwin`, or `dxc` installed:

```bash
tar -xzf VIcious-v0.1.0-linux-x64.tar.gz
cd VIcious-v0.1.0-linux-x64
cp options.ini.example options.ini
# Set game_dir=/path/to/your/game in options.ini (or write it into game-dir.txt)

# Optional: download/verify runtime DLLs ahead of time without launching
./start.sh --setup

# Launch (on a first interactive run without deps/.licenses or d3dcompiler_47.dll,
# start.sh runs ./build.sh --deps-only automatically once before launching)
./start.sh
```

- **First-run auto-setup:** When running in an interactive terminal (`stdin` is a TTY) without `--check-config`, `--safe`, `--rebuild`, `--setup`, `probe`, or `warm`, if `deps/.licenses` does not exist yet and no native 64-bit `d3dcompiler_47.dll` is found in `D3DCOMPILER_47`, `bin/`, beside `larp.exe`, or `deps/`, `launch-linux.sh` automatically runs `./build.sh --deps-only` once before launching. Non-interactive launches (e.g. Steam Game Mode or piped stdin) never block on prompts.
- **Revisiting licenses or refreshing DLLs:** Run `./start.sh --setup --prompt-licenses` (setup only), `./start.sh --prompt-licenses` (re-prompt then launch), or `./start.sh --setup --reinstall` (re-install pinned FSR, DLSS, Streamline, and XeSS DLLs).
- **Extracted-release layout:** Keep `start.sh`, `launch-linux.sh`, `launcher-options.sh`, `gamemode-session.sh`, `gamescope-session.sh`, `radv-rdna2.sh`, `radv-build.sh`, `build.sh`, `patches/`, and `vkd3d-proton/` together beside `bin/` (`bin/larp.exe` and `bin/shader-replace/`). Downloaded runtime DLLs land in `deps/d3dcompiler_47.dll`, `bin/fsr/`, `bin/dlss/`, `bin/streamline/`, and `bin/xess/` and are discovered automatically on launch.

---

## Building & Deploying

```bash
# Download/verify runtime DLLs only (no Rust/LLVM/MSVC/DXC required)
./build.sh --deps-only

# Release build -> target/x86_64-pc-windows-msvc/release/larp.exe
./build.sh

# Diagnostics build -> target/x86_64-pc-windows-msvc/diag/larp.exe
./build.sh --diag

# Build and deploy larp.exe (+ shader-replace, d3dcompiler_47.dll and fetched fsr/dlss/streamline) into an extracted bin/
./build.sh --deploy /path/to/larp/bin
```

- **Interactive license prompts:** On a bare `./build.sh`, the script asks before downloading license-gated components:
  1. MSVC + Windows SDK via [`xwin`](https://github.com/Jake-Shadle/xwin) into `./deps/msvc` ([Microsoft Software License Terms](https://go.microsoft.com/fwlink/?LinkId=2086102))
  2. Native x64 `d3dcompiler_47.dll` into `./deps/` ([Windows SDK License](https://aka.ms/WinSDKLicenseURL))
  3. Optional `F10` runtime DLLs: AMD FidelityFX (`bin/fsr/`), NVIDIA DLSS (`bin/dlss/`), NVIDIA Streamline (`bin/streamline/`) and Intel XeSS (`bin/xess/`)
  - Declined choices are remembered in `deps/.licenses`; pass `--prompt-licenses` to ask again, `--reinstall` to refresh FSR/DLSS/Streamline/XeSS, or `*_ACCEPT_LICENSE=1` for non-interactive runs.
  - If running `xwin` manually, use `xwin --accept-license splat --use-winsysroot-style --preserve-ms-arch-notation --output deps/msvc` (plain `xwin splat` layout is rejected).
- **DXC:** Auto-downloads DXC `v1.10.2611` into `./deps/dxc` on `x86_64` Linux (or reuses a manual `deps/dxc/bin/dxc` + `lib/libdxcompiler.so`). Set `DXC=/path/to/dxc` or `DXC_FETCH=0`. Precompiled `SHADER_REPLACE_DIR` covers replacement shaders only — without an HLSL 2021-capable `dxc` (and `DXC` unset), the build falls back to SDR-only mode if all replacement shaders are current. Missing or stale replacements require DXC.
- **Running `--diag` builds:** `launch-linux.sh` runs `bin/larp.exe` or `target/.../release/larp.exe` by default. To run a `--diag` build, use `./build.sh --diag --deploy bin`, `LARP_EXE=target/x86_64-pc-windows-msvc/diag/larp.exe ./start.sh`, or `PROFILE=diag ./start.sh --rebuild`.
- **Extracted-release layout:** When deploying a source build into an extracted folder outside the git checkout, keep `start.sh`, `launch-linux.sh`, `launcher-options.sh`, `gamemode-session.sh`, `gamescope-session.sh`, `radv-rdna2.sh`, `radv-build.sh`, `build.sh`, `patches/`, and `vkd3d-proton/` together beside `bin/`.

### Build Stamp & Stale-Build Detection

`larp.exe` embeds the git commit it was built from (`-dirty` if any modified or untracked files exist under `apps`, `crates`, `shaders`, `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, or `.cargo`; docs-only edits do not mark a build dirty; builds outside git report `unknown`). It appears in the window title, the first output line (`larp           <commit>`), and `larp.exe --version`.

When a source checkout is present (`.`, `./src`, or `LARP_SRC`), `launch-linux.sh` compares `larp.exe`'s stamp against the checkout and warns if they differ or if `bin/larp.exe` is older than a differing `target/` build. Run `./start.sh --rebuild` to rebuild and launch in one step, or set `LARP_EXE=...` to bypass the check.

---

## PlayStation Controllers & Input

### Direct-HID Sony Stack (Linux / Wine)

`larp` communicates directly with Sony controllers over Wine's `Z:\dev\hidrawN` (automatic fallback to SDL3/XInput when no Sony pad is connected, on native Windows, or with `SONY_PAD=0`):

| Feature | DualSense / Edge (USB) | DualSense / Edge (Bluetooth) | DualShock 4 v1 / v2 / Adapter |
|---|:---:|:---:|:---:|
| Full input & hotplug | Yes | Yes | Yes |
| Motor rumble (`RUMBLE_GAIN`) | Yes | Yes | Yes |
| RGB light bar | Yes | Yes | Yes |
| L2/R2 adaptive triggers | Yes | Yes | — |
| PS5 R2 vehicle throttle notch (70%) | Yes | Yes | — |
| PS5 rumble split curve | Yes | Yes | — |
| 4-ch 48 kHz USB audio haptics | Yes | — *(USB only)* | — |
| DualSense internal speaker | Yes | — *(USB only)* | — |

Supported Sony IDs (`VID 0x054C`): DualSense (`0x0CE6`), DualSense Edge (`0x0DF2`), DualShock 4 v1 (`0x05C4`), DualShock 4 v2 (`0x09CC`), and Sony USB Wireless Adapter (`0x0BA0`, with unpaired idle filtering).

- **DualSense Speaker:** Automatically routes controller-speaker audio (phone, GPS, radio, mini-games) to channels 1–2 of the USB audio endpoint when a DualSense is on USB (otherwise sounds stay on main audio). Adjust volume live in `F10` (**Controller speaker volume**, default `10 dB`), disable with `SPEAKER=0`, force before pad detection with `SPEAKER=1`, or copy the police scanner too with `SPEAKER_SCANNER=1`.
- **Haptics & Rumble:** `HAPTICS_GAIN_DB` (default `8.0`) controls 4-ch USB haptics independently of `SPEAKER`. `DUALSENSE_RUMBLE=0` disables HID motor rumble (keeping pure USB haptics on DualSense; disables motor rumble on DS4 as well). `RUMBLE_GAIN` (`0.5`–`8`, default `1`) scales motor strength.
- **Permissions:** If `logs/play.log` logs `sony-pad: failed to open hidraw node`, ensure your user has udev read/write permissions on `/dev/hidraw*`.
- **PlayStation Icons & Live Prompts:** `data/dualsense-icons/` (`platform.ttpf` + `platform_ps5.input_icons.gfx`) is included. `PROMPTS=auto` (default, also in `F10` → **Controls**) switches prompts live across keyboard/mouse, Xbox, and PlayStation; `DUALSENSE_ICONS=auto|1|0` controls PlayStation asset loading.

### Raw Mouse & Keyboard Bindings

- **1:1 raw mouse camera look** (`NATIVE_MOUSE=1` default) with live sensitivity (`MOUSE_SENS`), Y-invert (`MOUSE_INVERT_Y`), quick-select wheel sensitivity (`WHEEL_SENS`), vehicle auto-centre (`VEHICLE_AUTO_CENTRE=auto|off|on`), and menu/map mouse support (`MENU_MOUSE=1`). `INPUT_METHOD=auto|controller|keyboard` (also in `F10` → **Controls**, live) picks what the game takes input from: `controller` ignores keyboard and mouse and leaves the cursor free, `keyboard` ignores controllers and stops their rumble and DualSense trigger effects and haptics. The F10 menu, F9 and Alt+Enter work with any.
- **Live bindings:** Rebind keys directly in `F10` → **Bindings** or edit `data/bindings.ini` while the game runs (reloaded automatically). Point `BINDINGS=/path/to/bindings.ini` to a custom file, or set `BINDINGS_ONLY=1` to disable legacy hardcoded fallback keys.

---

## HDR10 Output

`larp` supports native HDR10 (`R10G10B10A2`, ST 2084 / BT.2020) including with Frame Generation:

- **Linux (Wayland):** Enable HDR in your Wayland compositor (e.g., KDE Plasma Display Settings) and launch with:
  ```bash
  WAYLAND=1 ./start.sh
  ```
  The launcher enables `winewayland.drv` and sets `DXVK_HDR=1` (if unset) when `HDR=on` or when `HDR=auto` with active Wayland mode. *(Falls back to X11 if `WAYLAND_DISPLAY` is unset or Proton lacks `winewayland.so`.)*
- **Live `F10` controls (Picture page):** **HDR output** (`auto`/`on`/`off`, takes effect next launch), **HDR peak brightness** (default `1000` nits), **HDR paper white** (default `203` nits), and **HDR tonemapper** (`title` / `psychov`). `HDR_UI_WHITE` adjusts SDR UI brightness independently via env var.
- **Experimental `psychov` tonemapper:** Replaces the final tone/output LUT in the main scene composite using RenoDX PsychoV (MIT, `crates/larp-gpu/src/hdr/renodx/LICENSE`) anchored to the title's own luminance and contrast curve. Other composite variants retain the title's curve; compare `title` and `psychov` live in `F10` (leave `HDR_TONEMAP` unset so the menu isn't locked).
- **Fallbacks:** If the swap chain refuses HDR10, the composite shader rolls highlights smoothly to SDR (frame captures of HDR10 are also 8-bit SDR roll-offs). If the GPU driver rejects the composite pipeline itself, planes draw undecoded with wrong colors — set `HDR=off`.

---

## AMD GPUs (Mesa RADV, RDNA 2, RDNA 3 & Strix Halo)

### Patched `vkd3d-proton` (Included)

[`vkd3d-proton/`](../vkd3d-proton/) ships prebuilt 64-bit `d3d12.dll` and `d3d12core.dll` built from [vkd3d-proton](https://github.com/HansKristian-Work/vkd3d-proton) commit `71cae091b065` (`subprojects/dxil-spirv` at `b540c8a2484e`) with `-Denable_extended_emulation=true` and two patches in [`patches/`](../patches/):

1. [`patches/vkd3d-proton-wave32.patch`](../patches/vkd3d-proton-wave32.patch) — Caps `WaveLaneCountMax` to 32 (when `minSubgroupSize <= 32`) and requests the minimum subgroup size when `maxSubgroupSize > 32` under `VKD3D_FORCE_WAVE32=1`.
2. [`patches/dxil-spirv-typed-uav-coherence.patch`](../patches/dxil-spirv-typed-uav-coherence.patch) — Marks typed UAV buffers coherent across workgroup barriers to prevent face/skinning corruption on RADV.

<details>
<summary><strong>Rebuilding the patched vkd3d-proton DLLs from source</strong></summary>

`vkd3d-proton` is LGPL-2.1 ([`vkd3d-proton/LICENSE`](../vkd3d-proton/LICENSE)). Check out `71cae091b065` with submodules (`dxil-spirv` at `b540c8a2484e`), apply `patches/vkd3d-proton-wave32.patch` at the root and `patches/dxil-spirv-typed-uav-coherence.patch` in `subprojects/dxil-spirv`, then:

```bash
meson setup --cross-file build-win64.txt --buildtype release --strip \
  -Denable_extended_emulation=true \
  --prefix "$PWD/inst" --bindir x64 --libdir x64 build-x64
ninja -C build-x64 install
cp inst/x64/d3d12.dll inst/x64/d3d12core.dll /path/to/VIcious/vkd3d-proton/
```

</details>

### AMD Architecture Notes

- **AMD GPUs (`RX 6000` / `7000` / `9000`):** `HEAP_FIRST_LANE=1` auto-enables on all AMD GPUs (prevents WQM helper-lane divergence on pixel-shader heap indices).
- **AMD RDNA 2 (`RX 6000` / `W6000`):** `HEAP_NONUNIFORM=3e28ebd6128bd351` also auto-enables on RDNA 2. If ray tracing still shows artifacts under RADV, try `RT_COPY_SRV=1` (experimental; set `RT_COPY_SRV=0` to hide the launcher note).
  - **Mesa 26.3+ RADV screen-wide corruption (`BARRIER_PFP_SYNC` & `radv-build.sh`):** Mesa commit `ed9f7acc` (first shipped in Mesa 26.3.0) stopped unconditionally setting `PFP_SYNC_ME` on GFX10 cache flushes, leaving it only on pipeline barriers whose destination stages include `INDEX_INPUT`, `DRAW_INDIRECT`, `COPY_INDIRECT`, `CONDITIONAL_RENDERING`, `COMMAND_PREPROCESS`, `ACCELERATION_STRUCTURE_BUILD`, or `ACCELERATION_STRUCTURE_COPY`. On RDNA 2 (GFX10.3), this triggers progressive screen-wide corruption on Mesa 26.3.0 / 26.3.1 / 27.0-devel (Mesa `<= 26.2.6` is unaffected).
    - **Automatic detection & workaround:** On RDNA 2, `launch-linux.sh` resolves the active 64-bit `libvulkan_radeon.so` via Vulkan loader rules and reads its Mesa version directly from the ELF (no `vulkaninfo` required). If an unpatched Mesa `26.3+` driver is detected, `launch-linux.sh` **automatically enables `BARRIER_PFP_SYNC=1`** (`LARP_BARRIER_PFP_SYNC=1`) — injecting `D3D12_BARRIER_SYNC_INDEX_INPUT` on DIRECT enhanced barriers and appending a `SYNC_INDEX_INPUT` global barrier after layout-changing/split enhanced barriers and non-deferred narrow legacy `ResourceBarrier` calls (no cache flushes/invalidations; one `VS_PARTIAL_FLUSH` where a standalone global barrier is appended). `--safe` keeps this default on unpatched Mesa 26.3+ while bypassing managed ICDs, saved state, and prompts. Set `BARRIER_PFP_SYNC=0` to disable it.
    - **3-choice prompt (once per driver binary):** On an interactive terminal, `launch-linux.sh` also offers three choices once per `libvulkan_radeon.so` SHA-256 (stored in `deps/radv/state`, so it never spams twice for the same build, and re-checks if a distro update installs a new unpatched 26.3.x binary; non-TTY / Steam Game Mode launches and F10 restarts never block):
      1. **Roll back to Mesa 26.2.6:** Builds an isolated per-game RADV 26.2.6 (`./radv-build.sh rollback`, RADV-only, LLVM disabled, built-in RADV driconf compiled in via `-Dxmlconfig=disabled`, zero root, applied only to Wine via `VK_DRIVER_FILES` so system Mesa and gamescope stay untouched), or prints distro-specific rollback steps if build dependencies are missing.
      2. **Patch the driver:** Builds an isolated per-game patched RADV at the host's Mesa version with [`patches/mesa-radv-rdna2-pfp-sync.patch`](../patches/mesa-radv-rdna2-pfp-sync.patch) (`./radv-build.sh patch`, restoring `AC_BARRIER_PFP_SYNC_ME` on GFX10.3 GFX flushes and embedding the `-larp-pfpsync1` version suffix). When a managed per-game RADV is active, `BARRIER_PFP_SYNC` stays off automatically.
      3. **Do nothing:** Keeps the system driver (with `BARRIER_PFP_SYNC=1` auto-enabled) and records its SHA-256 so the prompt does not reappear until the driver changes.
    - **Returning to the system driver:** To stop using a per-game RADV build and return to your system Mesa driver, remove `deps/radv` (`rm -rf deps/radv`).
    - **Self-built / externally patched Mesa 26.3+:** Because stripped `libvulkan_radeon.so` binaries cannot be reliably inspected by disassembly, append `-larp-pfpsync1` to Mesa's `VERSION` file if you build Mesa yourself (so `launch-linux.sh` recognizes it automatically), or pick **Do nothing** once (or set `RDNA2_MESA_FIX=ignore`) to silence prompts for that exact binary's SHA-256.
    - **Barrier-workaround scope:** `BARRIER_PFP_SYNC=1` covers `larp-gpu`'s own barriers, but cannot inject `PFP_SYNC_ME` into pre-meta flushes during legacy image transitions or split (>64) enhanced barrier batches, `vkd3d-proton`'s deferred trivial `COPY_DEST <-> SHADER_RESOURCE` batches, `vkd3d-proton`'s internal barriers, external middleware (e.g. FSR DLLs), or RADV's own non-barrier internal cache flushes; using a patched or `<= 26.2.6` RADV driver via `./radv-build.sh` covers all of them.
- **AMD RDNA 3 — FSR 4 Frame Generation (`--fsr4-fg`):**
  ```bash
  ./start.sh --fsr4-fg
  ```
  Sets `FSR4_UPGRADE=1` and `DXIL_SPIRV_CONFIG=wmma_rdna3_workaround` (emulating FP8 WMMA in FP16 while keeping FSR 4 upscaling on INT8). On RDNA 4 (RX 9000, Radeon AI PRO R9000), which runs FP8 natively, it does not set the workaround, so the upscaler keeps its FP8 model. It does this only when the game surely plays on RDNA 4: every discrete AMD GPU in the machine is RDNA 4 (a Ryzen's integrated graphics are ignored unless `DRI_PRIME`, or a `MESA_VK_DEVICE_SELECT` other than `vendor:device`, picks the GPU; `FSR4_FG_FP8_COUNT_IGPU=1` counts them; cards bound to `vfio-pci` are ignored), or `MESA_VK_DEVICE_SELECT=1002:<device id>!` (with the `!`, and `DRI_PRIME` unset or `0`, as it overrides that) names an RDNA 4 card. When it keeps the emulation beside another AMD GPU, it prints a warning that names that GPU and the setting to change. With another AMD card beside it, use that or set `FSR4_FG_FP8_EMULATION=0`. A `DXIL_SPIRV_CONFIG=wmma_rdna3_workaround` you set yourself is kept unless `FSR4_FG_FP8_EMULATION=0`. Requires a 64-bit `amdxcffx64.dll` (from Proton's FSR 4 upgrade files; not fetched by `build.sh`) in `fsr4/` or `bin/fsr/`. Select FSR as the frame generator in `F10`. On RDNA 3, the first generated frame pauses briefly while compiling the emulated FP8 model.
- **Apex Neural Rendering frame generation (`anr`, any card):** an opt-in third frame generator, shown and paced by the layer like FSR's, up to 4x. It is not bundled and `build.sh` does not fetch it (its redistribution terms are not settled): download `anr-fg-V.B20-addon.zip` from the [FG-V.B20 release](https://github.com/apex-compute/ANR/releases/tag/FG-V.B20), check its SHA-256 is `750885d982b0e58e815004da698999f3b85f20c84a28c33cc15ae54e555f70ae`, and copy its `Apex Neural Rendering FG/dlssg` folder, unchanged and whole (`nvngx_dlssg.dll`, `nr_fg.ini` and the model folders), to `bin/anr/dlssg/` (or set `ANR_PATH`). Nothing is renamed: larp loads that `nvngx_dlssg.dll` by its full path, searching only its own folder and System32, and drives it without NVIDIA's NGX core. No OptiScaler is needed; the add-on's `install.sh` is not used. Then pick `anr` as the frame generator in `F10` (or `LARP_FRAME_GENERATOR=anr`) and a count in Frame generation; the layer's upscaler (DLSS or FSR) must be on. The provider loads at the first present that asks for it (a short pause), and the F10 status line says why when it is not there. It is not offered in a run with NVIDIA Streamline set up (Streamline loads NVIDIA's DLL of the same name: start with `STREAMLINE_DIR=/nonexistent` to use ANR on NVIDIA) or with `FSR_FG_PROXY=1`. The provider writes its own log, `nr_fg-*.log`, beside itself.
- **Intel XeSS (experimental).** The build prompts for permission to download [Intel XeSS SDK 3.0.2](https://github.com/intel/xess/releases/tag/v3.0.2). Use `--prompt-licenses` to revisit the choice. A manual install uses `XeSS_SDK_3.0.2.zip` (SHA-256 `88b8a373f30e33f3558a77a93e634f11b8132fc3047ea1a8edeead32b8471990`). Copy `bin/libxess.dll`, `bin/libxess_fg.dll`, `bin/libxell.dll`, `LICENSE.txt` and `third-party-programs.txt` unchanged into `xess/` beside `larp.exe`. The loader searches that folder and System32. The build preserves partial manual installs. Deployment requires the complete set. Without `--deploy`, the build copies it beside the release or diagnostic executable under `target/`.
  - **Upscaling.** Select `xess` in F10 or use `UPSCALER=xess`. XeSS takes the title's FidelityFX dispatch. Leave TAA at default. If initialization fails, the layer tries FSR, then DLSS, then the title's own renderer. Check F10 and the `XeSS upscaler` log lines.
  - **Frame generation.** Select `xess` as the F10 generator or use `LARP_FRAME_GENERATOR=xess`. Switching to or from it requires a restart because XeSS owns the swap chain. Leave `FSR_FG_PROXY` off. Streamline is disabled in this mode. Enable XeSS, FSR or DLSS upscaling and select a supported multiplier (usually `2x` on non-Intel GPUs). The SDK receives a scene without UI when available. Unsafe or missing inputs skip generation for that frame. F9 counts extra frames reported by the SDK. This measures presents, not the intervals between physical display refreshes.
- **AMD Strix Halo (`Radeon 8050S/8060S`):** Opt-in experimental UMA build in [`vkd3d-proton-strix-halo/`](../vkd3d-proton-strix-halo/) via `VKD3D_STRIX_HALO_UMA=1`; see [docs/LINUX-UMA-MLFG.md](LINUX-UMA-MLFG.md).

---

## NVIDIA GPUs (DLSS, Reflex & Streamline)

When NVIDIA's Linux kernel driver is loaded (`/proc/driver/nvidia/version`), `launch-linux.sh` automatically:
1. Syncs the host driver's NGX core (`_nvngx.dll`, `nvngx.dll`) from `nvidia/wine` beside `libGLX_nvidia.so.0` (or `NVIDIA_WINE_DLL_DIR`) into the prefix.
2. Syncs Proton's `dxvk-nvapi` (`nvapi64.dll`, `nvofapi64.dll`) and sets `DXVK_ENABLE_NVAPI=1` (unless already set).

- A bare `./build.sh` can fetch the DLSS model (`bin/dlss/nvngx_dlss.dll`) and NVIDIA Streamline (`bin/streamline/` — required for DLSS Frame Generation).
- The driver's shader cache is kept in `cache/nvidia` (up to 32 GiB) instead of its default ~1 GB one, which cannot hold larp's ~100,000 pipelines: after a vkd3d-proton or larp update the pipelines whose code did not change come from it instead of a full recompile. `__GL_SHADER_DISK_CACHE_FORMAT_COMPATIBILITY=0` keeps the driver's current cache format, which a set cache path would otherwise swap for an older one that stops indexing past 4 GiB. A `cache/nvidia` written by an earlier launcher is in the older format, so the first start after updating rebuilds it once. Set `__GL_SHADER_DISK_CACHE_PATH` / `__GL_SHADER_DISK_CACHE_SIZE` / `__GL_SHADER_DISK_CACHE_FORMAT_COMPATIBILITY` to override.
- Set `NVIDIA=0` if playing on a non-NVIDIA GPU on a dual-GPU machine (`MESA_VK_DEVICE_SELECT` targeting another vendor also disables it); `NVIDIA=1` forces it on. Check `[launcher] nvidia=` in `logs/play.log`.

---

## Native `d3dcompiler_47.dll` (Host Ray Tracing)

`larp.exe` compiles five host ray-tracing compute shaders through `d3dcompiler_47.dll`. Wine's built-in `libvkd3d-shader-1.dll` is reported to fail on two of them (`E5005`), turning host ray tracing off.

Provide a native **64-bit** Microsoft `d3dcompiler_47.dll` via any of:
- `./start.sh --setup` or `./build.sh --deps-only` (or `./build.sh` when building from source; interactive prompt or `D3DCOMPILER_ACCEPT_LICENSE=1`) — extracts it from `Microsoft.Windows.SDK.CPP` into `deps/d3dcompiler_47.dll`
- Copy a 64-bit copy (never `SysWOW64`) into `bin/d3dcompiler_47.dll` (`mkdir -p bin` first in a checkout)
- Pass `D3DCOMPILER_47=/path/to/d3dcompiler_47.dll` (aborts if invalid)

> **License note:** `Microsoft.Windows.SDK.CPP` is governed by the [Windows SDK License](https://aka.ms/WinSDKLicenseURL), whose grant is worded for programs running on a Microsoft OS. Whether it covers Wine use or redistribution is for you to judge; pass `D3DCOMPILER_FETCH=0` to build without it.

`launch-linux.sh` searches `D3DCOMPILER_47`, `bin/`, the folder containing `larp.exe`, and `deps/`, backs up any existing non-symlink file in `system32`, and restores it if no valid source DLL remains. Missing/invalid warnings print to terminal `stderr`.

---

## Steam Non-Steam Shortcut & Game Mode

- `launch-linux.sh` strips conflicting Steam-exported `WINEDLLOVERRIDES` entries (`d3d12`, `d3d12core`, `dxgi`, `d3d11`, `d3dcompiler_47`, `mmdevapi`, `winemenubuilder.exe`, plus `nvapi64`/`nvofapi64` when NVIDIA setup is active) so Wine built-ins do not take over.
- Steam's Fossilize layer is disabled (`DISABLE_VK_LAYER_VALVE_steam_fossilize_1=1`), and Steam's Mesa cache env vars are replaced with `cache/mesa` (`32G`) unless `LARP_KEEP_STEAM_MESA_CACHE=1` is set.
- **Repo write guard & cache GC:** Inside a git checkout, `launch-linux.sh` adds `.gitignore` (`*`) in `cache/`, `data/`, `logs/`, and `prefix/` (if absent) and excludes an in-checkout game dir via `.git/info/exclude`. Pipeline and shader caches auto-prune stale entries (>7 days unused / >8 GiB unseen) after a complete menu warm-up (`CACHE_GC=0` disables).

# Linux Native Fixes & Build Guide

This fork integrates the Linux / AMD RADV / PlayStation controller / phone-call / phone-camera fixes **natively** into the `larp` Rust workspace, with each feature merged as an individual PR on top of upstream:

1. **`feat/phone-call-dsp`** — Native phone-call audio DSP fix in `crates/larp-hle/src/modules/dsp.rs` (`chad.dll` HLE). Passes short-IR phone convolutions (`<= 65536` floats) through with `5.0x` gain and a 4th-order Butterworth `300–3400 Hz` telephone band-pass filter while keeping long room reverbs (`>= 135168` floats) silent. Configurable via `LARP_DSP_PASS`, `LARP_DSP_PASS_GAIN`, `LARP_DSP_PASS_MAX_IR`, `LARP_DSP_PHONE`, and `LARP_DSP_LOG`.
2. **`feat/phone-camera-copyback`** — Native GPU-to-CPU readback for the phone camera (`960x536` linear `R8G8B8A8_UNORM` 1-mip 1-slice single-sample render target) in `crates/larp-gpu/src/copyback/buffers.rs` & `watch.rs`, fixing black saved Gallery / SMS photos. Opt out with `LARP_PHONE_PHOTO_BACK=0`.
3. **`feat/sony-controllers`** — Native PS5 DualSense (`054c:0ce6`, `054c:0df2`) and PS4 DualShock 4 (`054c:05c4`, `054c:09cc`, `054c:0ba0`) direct-HID stack over Wine's `Z:\dev\hidrawN` in `crates/larp-loader/src/{sony_pad,pad_effects,haptics}.rs` and `crates/larp-hle/src/modules/gameinput/sony_hid.rs`. Includes USB & Bluetooth support (with IEEE CRC-32), unpaired `0ba0` dongle filtering, shared device/generation tracking, RGB light bar (DualSense & DS4), L2/R2 adaptive triggers (DualSense), 4-ch 48 kHz WASAPI USB audio haptics (DualSense), identity-verified exit reset, and automatic fallback to SDL3/XInput. Opt out with `LARP_SONY_PAD=0`.
4. **`feat/ps5-icons`** — Native PS5 controller picture (`platform.ttpf`) and Scaleform button prompt (`platform_ps5.input_icons.gfx`) overrides in `crates/larp-hle/src/modules/{ps5_icons,files,dstorage}.rs`, used when `LARP_DUALSENSE_ICONS_PATH` points at a directory containing those assets and either `LARP_DUALSENSE_ICONS=1` or a DualSense/DualShock 4 is connected when the title loads them (`auto`, the default).
5. **`feat/linux-launcher`** — Cross-compilation helper (`build.sh`), hardened Proton launcher (`launch-linux.sh` with `options.ini` support, fresh-prefix `libvkd3d-*` + 64-bit DXVK `dxgi.dll` handling, native `d3dcompiler_47.dll` install for host ray tracing, `SDL_JOYSTICK_DISABLE_UDEV=1` for mid-game controller hotplug inside `unshare -rn`, `LARP_NO_NETNS=1`, and concise failure diagnostics), and AMD RADV `vkd3d-proton` / `dxil-spirv` patches in `patches/`.
6. **`feat/controller-hotplug`** — Startup diagnostic in `crates/larp-hle/src/modules/gameinput/sdl/hotplug.rs` that detects when Wine is running inside an isolated network namespace without `SDL_JOYSTICK_DISABLE_UDEV` and warns that hotplugged/woken controllers will not be seen.
7. **`feat/dualsense-speaker`** — DualSense internal-speaker playback in `crates/larp-loader/src/{haptics,pad_audio,sony_pad}.rs`, ported from [VIctory-xmem#589](https://github.com/lobomfz/VIctory-xmem/pull/589). Recreates the PS5 build's mono `Pad` mix group with byte-checked patches to the title's mixer, so the controller-speaker sounds (effect route 6: phone, GPS, cop radio, some mini-game audio) play on channels 1 and 2 of the 4-ch USB endpoint beside the haptics, and unmutes the pad's speaker over HID. USB only. Configurable via `LARP_SPEAKER`, `LARP_SPEAKER_GAIN_DB`, and `LARP_SPEAKER_SCANNER`.
8. **`feat/hdr-output`** — HDR10 output on Wine's Wayland driver in `crates/larp-gpu/src/hdr.rs` and `crates/larp-hle/src/modules/display.rs`: the title is told the display is in HDR mode, and its PQ planes are composited into an HDR10 swap chain. Peak brightness, paper white and an experimental RenoDX PsychoV tonemapper can be set from the F10 menu. See [HDR output](#hdr-output).
9. **`feat/dualsense-ps5-parity`** — DualSense parity with the PS5 build, ported from [VIctory-xmem#367](https://github.com/lobomfz/VIctory-xmem/pull/367) and [#284](https://github.com/lobomfz/VIctory-xmem/pull/284). In `crates/larp-loader/src/vehicle_notch.rs`, R2 gets the PS5 notch at 70% of the pull in vehicles. In `crates/larp-loader/src/ps5_rumble.rs`, a single rumble strength is split between the motors with the PS5 curve. Both apply only while a DualSense is the active pad. `LARP_RUMBLE_GAIN` scales the motors (default 1×). `LARP_PAD_EFFECTS_LOG=1` also logs each change of a trigger's effect.

---

## Building `larp.exe` on Linux

Requirements:
- Rust toolchain matching `rust-toolchain.toml` with target `x86_64-pc-windows-msvc`
- `clang-cl`, `lld-link`, `llvm-lib`
- An MSVC + Windows SDK sysroot: point `MSVC_SDK=/path/to/msvc` at one, or place it in
  `./deps/msvc`. If none is found, `build.sh` can download it with
  [`xwin`](https://github.com/Jake-Shadle/xwin) into `./deps/msvc`. That needs you to
  accept the [Microsoft Software License Terms](https://go.microsoft.com/fwlink/?LinkId=2086102),
  so `build.sh` asks first on an interactive run (or run `XWIN_ACCEPT_LICENSE=1 ./build.sh`).
  A no is remembered in `deps/.licenses`; `--prompt-licenses` asks again. To run xwin yourself, use
  `xwin --accept-license splat --use-winsysroot-style --preserve-ms-arch-notation --output deps/msvc`:
  the build passes the sysroot as `/winsysroot`, which needs that layout, and `build.sh` stops
  on the `crt/` + `sdk/` layout that a plain `xwin splat` makes.
- `dxc` (DirectX Shader Compiler). If none is found, `build.sh` downloads DXC 1.10.2611
  into `./deps/dxc` on the first build and uses it from then on. Set `DXC=/path/to/dxc`
  to name one, or `DXC_FETCH=0` to download nothing. Precompiled `shader-replace/` assets
  (`SHADER_REPLACE_DIR=/path/to/shader-replace`) stand in for the replacement shaders
  only: the HDR present pass has no precompiled form, so a build without `dxc` has no
  HDR output (it says so, at build time and in the F10 menu).
- A native x64 `d3dcompiler_47.dll` for host ray tracing under Wine, in `bin/`, `./deps/`,
  or the `--deploy` directory, or named with `D3DCOMPILER_47=/path/to/dll` as for the launcher.
  If none is found, `build.sh` asks before extracting it from the official
  `Microsoft.Windows.SDK.CPP` NuGet package into `./deps/d3dcompiler_47.dll`
  (`D3DCOMPILER_DIR=/path/to/dir` changes the destination); `D3DCOMPILER_ACCEPT_LICENSE=1 ./build.sh`
  answers without the prompt, and `D3DCOMPILER_FETCH=0 ./build.sh` builds without it.
  A no is remembered in `deps/.licenses`; `--prompt-licenses` asks again. See below for the licence.
- The optional F10-menu files: on a bare `./build.sh` it offers to fetch AMD's FidelityFX
  SDK DLLs into `bin/fsr/`, NVIDIA's DLSS model into `bin/dlss/`, and NVIDIA Streamline
  into `bin/streamline/`. Each prompt names its vendor licence; a no is remembered in
  `deps/.licenses`. `--reinstall` installs them again, `--prompt-licenses` asks again
  after a no, and `FSR_ACCEPT_LICENSE=1`, `DLSS_ACCEPT_LICENSE=1` or
  `STREAMLINE_ACCEPT_LICENSE=1` answer without a prompt. `--deploy` copies the three
  folders beside `larp.exe`.

Build release binary:

```bash
./build.sh
```

Build and install directly into an extracted `larp` folder's `bin/` directory:

```bash
./build.sh --deploy /path/to/larp/bin
```

---

## Launching on Linux (Proton / Wine)

Copy `launch-linux.sh` and `launcher-options.sh` (and your freshly built `larp.exe` into `bin/larp.exe`) into your extracted `larp` directory, or run directly from the repo with `GAME_DIR`:

```bash
GAME_DIR="/path/to/GTA6-Xbox-v1.0.2.1" ./launch-linux.sh
```

### Which build runs

`larp.exe` records the commit it was built from, followed by `-dirty` when the source differed from that commit (an edited README does not count). It shows it in the window title after `larp`, on the first line of its output (`larp           14f14a4`) and in `larp.exe --version`; a build made outside a git checkout says `unknown`.

The launcher runs `bin/larp.exe` when there is one, whatever was pulled or built since. When the source is at hand (the launcher is run from the checkout, a checkout is in `src/` beside it, or `LARP_SRC` names one), it reads that record from the file and warns when `larp.exe` is not the build of that source: built from another commit, built with or without uncommitted changes the source does not share, or older than the build in `target/`. To build the source and run the result in one step:

```bash
./launch-linux.sh --rebuild
```

It runs `build.sh` with the environment it was given, replaces `bin/larp.exe` when there is one, and starts that build. `LARP_EXE=/path/to/larp.exe` runs a build chosen on purpose, without the comparison.

Run from the repo, the launcher keeps what it writes out of git: its `cache/`, `data/`, `logs/` and `prefix/` each get a `.gitignore` holding only `*`, and a game directory placed inside the checkout is added to the clone's own `.git/info/exclude`. `larp.exe` refuses to write game-derived data into any other existing directory of the checkout; point `LARP_CACHE_DIR` or `LARP_DATA_DIR` outside it, at a directory that does not exist yet (it is created with that `.gitignore`), or at one that already holds it. The pipeline and shader caches under `cache/` clean themselves after a complete menu warm-up: stale entries and unused host folders or shader builds older than 7 days are removed while keeping active caches and recent rollbacks (`CACHE_GC=0` / `LARP_CACHE_GC=0` turns both sweeps off).

### FSR 4 frame generation

```bash
./launch-linux.sh --fsr4-fg
```

(or `FSR4_FG=1`) turns on what FSR 4 frame generation needs under Proton: `FSR4_UPGRADE=1`, so Proton's `amdxc64.dll` passes every FidelityFX request to the FSR 4 driver DLL, and `DXIL_SPIRV_CONFIG=wmma_rdna3_workaround`, so FP8 matrix work is emulated on RDNA3. It needs a 64-bit `amdxcffx64.dll` in `fsr4/` or `bin/fsr/`; the launcher installs it into the prefix and stops if there is none. That DLL comes from Proton's FSR 4 upgrade set, not from AMD's FidelityFX SDK, so `build.sh` does not download it with the `bin/fsr/` files. Choose FSR as the frame generator in the layer's settings or menu. On RDNA3 the first frame generation of a run compiles the FP8 model, emulated, which freezes the picture for some seconds (the title's watchdog is fed meanwhile); FSR 4's upscaler keeps its INT8 model.

### Started from Steam (non-Steam shortcut, Game Mode)

Steam exports its own `WINEDLLOVERRIDES` (for example `dxgi=n`) into a non-Steam shortcut's environment. An inherited `d3d12=b` or `dxgi=b` would put Wine's builtin D3D12 back in charge: no host device (`0x80004002`) and a nearly black picture. `launch-linux.sh` therefore drops inherited entries for `d3d12`, `d3d12core`, `dxgi`, `d3d11`, `d3dcompiler_47`, `mmdevapi` and `winemenubuilder.exe`, and keeps the rest. With NVIDIA setup on and dxvk-nvapi in the prefix, inherited `nvapi64` and `nvofapi64` entries are dropped too.

Steam also turns on its Fossilize capture layer and points `MESA_SHADER_CACHE_DIR` and `MESA_SHADER_CACHE_MAX_SIZE` at its own shader cache. The launcher always turns the layer off (`DISABLE_VK_LAYER_VALVE_steam_fossilize_1=1`). When Steam started it, it also drops those two variables, so the Mesa cache is `cache/mesa` at `32G` as elsewhere; `LARP_KEEP_STEAM_MESA_CACHE=1` keeps Steam's. Started from a terminal, a `MESA_SHADER_CACHE_DIR` or `MESA_SHADER_CACHE_MAX_SIZE` you set is used as it is.

### Native `d3dcompiler_47.dll` (host ray tracing)

`larp.exe` compiles the five compute passes that set up host ray tracing through `d3dcompiler_47.dll`. Wine's builtin copy is backed by `libvkd3d-shader-1.dll`, whose HLSL frontend is reported to fail on two of them (`Load4` and `InterlockedAdd` on `RWByteAddressBuffer`, error `E5005`); if any pass fails, host ray tracing is turned off and lighting is degraded.

Drop a native 64-bit Microsoft `d3dcompiler_47.dll` into `bin/` next to `larp.exe`, or have `build.sh` download it into `deps/`:

```bash
# Download: extract the x64 DLL from Microsoft.Windows.SDK.CPP (a 160 MB package, kept in cache/).
D3DCOMPILER_ACCEPT_LICENSE=1 ./build.sh

# Or copy it from a mounted Windows install or the Windows SDK (not SysWOW64):
cp "/mnt/windows/Program Files (x86)/Windows Kits/10/bin/<version>/x64/d3dcompiler_47.dll" bin/
cp /mnt/windows/Windows/System32/D3DCompiler_47.dll bin/d3dcompiler_47.dll
```

The package is under the [Windows SDK licence](https://aka.ms/WinSDKLicenseURL), which `build.sh` does not accept for you: nothing is downloaded without `D3DCOMPILER_ACCEPT_LICENSE=1`, and if no DLL is found, the build stops until you either accept it or set `D3DCOMPILER_FETCH=0`. Read it first; its grant is worded for programs that run on a Microsoft operating system, so whether it covers use under Wine, or passing the DLL on with a deployed build, is for you to judge.

`build.sh --deploy /path/to/larp/bin` also copies the DLL next to the deployed `larp.exe`. At launch, `launch-linux.sh` uses the path in `D3DCOMPILER_47=...` if set (and stops if that is not a 64-bit DLL), else the first 64-bit copy in `bin/`, the directory containing `larp.exe`, or `deps/`, and installs it into the prefix's `system32`, where the existing `d3dcompiler_47=n,b` override loads it ahead of Wine's builtin. What the prefix had before (a native copy of your own, or Wine's builtin) is set aside and comes back when the launcher no longer finds one to install. If the prefix ends up with only Wine's builtin, the launcher warns that host ray tracing may be disabled.

### Launcher configuration

The Linux launcher also reads console, Proton, Mesa/vkd3d, FSR and optional GameMode/MangoHud settings from `options.ini`. See [the configuration reference](docs/LAUNCHER-OPTIONS.md) and `options.ini.example`. Use `./launch-linux.sh --check-config` to check effective values without starting Wine.

Offline add-ons can be allowed by name in `options.ini`: `licenses=ultimate,vice_city` maps to the Ultimate Edition Upgrade (`9PN4LLBR8RCH`) and the Vintage Vice City Pack (`9PLVSSH8849X`); `owned_durables=` takes raw Store IDs in addition. The `DLC` page in the F10 menu writes the two named entries to `settings.ini`; the title asks for durable licences once, when its content starts, so a change takes effect at the next start. Restart before loading a save that uses either add-on.

### AMD RADV `vkd3d-proton` Patches

`vkd3d-proton/` next to `launch-linux.sh` holds a prebuilt 64-bit `d3d12.dll` and `d3d12core.dll`, which the launcher installs into the prefix. They are [vkd3d-proton](https://github.com/HansKristian-Work/vkd3d-proton) at commit `71cae091b065` (its `subprojects/dxil-spirv` at `b540c8a2484e`) with two of the patches in `patches/`, which AMD GPUs on Mesa RADV need:

- `patches/vkd3d-proton-wave32.patch` — Caps `WaveLaneCountMax` to 32 when `VKD3D_FORCE_WAVE32=1` so `larp.exe` uses Wave32 compute paths instead of dropping compute shaders.
- `patches/dxil-spirv-typed-uav-coherence.patch` — Marks typed UAV buffers coherent to avoid RADV face-network / skinning corruption.

The DLLs are built with `-Denable_extended_emulation=true`. Without it, vkd3d-proton turns off WMMA on cards without FP8 matrix support (RDNA3), and FSR 4 frame generation produces black frames (`Missing sufficient features to expose WMMA.`). With it, and with `DXIL_SPIRV_CONFIG=wmma_rdna3_workaround` set, RDNA3 runs FSR 4 frame generation's FP8 shaders emulated in FP16. FSR 4's upscaler keeps its INT8 model: larp hides that variable from Proton's `amdxc64.dll` while the upscaler is made.

`vkd3d-proton-strix-halo/` holds a second pair for AMD Strix Halo graphics (Radeon 8050S/8060S), built from vkd3d-proton v3.2 with a third patch, `patches/vkd3d-proton-strix-halo-uma.patch`. The launcher uses it only with `VKD3D_STRIX_HALO_UMA=1`, and says so on that hardware; see [docs/LINUX-UMA-MLFG.md](docs/LINUX-UMA-MLFG.md). It has not been run in the game.

vkd3d-proton is under the LGPL 2.1 (`vkd3d-proton/LICENSE`). To build the two DLLs yourself, check out that commit with its submodules, apply `patches/vkd3d-proton-wave32.patch` at the top and `patches/dxil-spirv-typed-uav-coherence.patch` in `subprojects/dxil-spirv`, then:

```bash
meson setup --cross-file build-win64.txt --buildtype release --strip \
  -Denable_extended_emulation=true \
  --prefix "$PWD/inst" --bindir x64 --libdir x64 build-x64
ninja -C build-x64 install
cp inst/x64/d3d12.dll inst/x64/d3d12core.dll /path/to/larp-linux/vkd3d-proton/
```

The log's `[launcher] vkd3d-proton=` line says which build a run used: `patched` (with the folder it came from), `stock` (Proton's own) or `none`. Without the patched build `VKD3D_FORCE_WAVE32` does nothing, the `Launching` line says so, and on a machine with an AMD GPU the launcher warns.

### NVIDIA (DLSS, Reflex)

`launch-linux.sh` starts Proton's `wine` directly, so it does for an NVIDIA card what Proton's own `proton` script would. When NVIDIA's kernel driver is loaded (`/proc/driver/nvidia/version` exists) it:

- copies the driver's NGX core (`_nvngx.dll`, `nvngx.dll`) into the prefix's `system32`, from `nvidia/wine` beside the driver's `libGLX_nvidia.so.0` (or `NVIDIA_WINE_DLL_DIR=...`), and exports `NVIDIA_WINE_DLL_DIR`;
- copies Proton's dxvk-nvapi (`nvapi64.dll`, `nvofapi64.dll`) there and sets `DXVK_ENABLE_NVAPI=1` unless you set it yourself, so DXVK reports the card as NVIDIA's instead of an AMD one.

That is what `larp.exe` needs to find DLSS and Reflex; whether the F10 menu offers each still depends on the card, the driver and the models in `bin/dlss/`, and the log's `dlss` and `Reflex:` lines say why one is not there.

DLSS frame generation also needs NVIDIA's Streamline, which the launcher does not install. Put `sl.interposer.dll`, `sl.common.dll`, `sl.dlss_g.dll`, `sl.reflex.dll`, `sl.pcl.dll` and the model `nvngx_dlssg.dll` in a `streamline` folder beside `larp.exe` (`bin/streamline/`), or name their folder with `LARP_STREAMLINE_DIR=...` (`streamline_dir` in `options.ini`). Without them the F10 menu does not offer it, and the log's `Streamline:` line says what was missing.

The launcher keeps track of its own copies: they follow the driver and Proton, and leave the prefix when NVIDIA setup is off. A different DLL already in their place is set aside as `<name>.larp-saved` and comes back then; one you put over the launcher's copy later is left alone.

Without NVIDIA's kernel driver none of this runs. On a machine that has the driver but plays on another card, set `NVIDIA=0` (a `MESA_VK_DEVICE_SELECT` that names another vendor's card does the same); `NVIDIA=1` forces it on. The log's `[launcher] nvidia=` line says what was decided and which folders were used.

The DLSS model (`nvngx_dlss.dll`) and Streamline's files are fetched by a bare `./build.sh` into `bin/dlss/` and `bin/streamline/` (see [Building `larp.exe` on Linux](#building-larpexe-on-linux)); the launcher still takes the driver's NGX core and Proton's dxvk-nvapi from the driver and the runner, and the log's `dlss` lines say which part is missing when one is.

### AMD (FSR)

`larp.exe` loads AMD's FidelityFX runtime from `LARP_FSR_PATH`, which `launch-linux.sh` sets to `bin/fsr/` when that folder exists (`fsr_path` in `options.ini`). The folder needs the 64-bit DX12 files from AMD's FidelityFX SDK:

- `amd_fidelityfx_loader_dx12.dll`
- `amd_fidelityfx_upscaler_dx12.dll`
- `amd_fidelityfx_framegeneration_dx12.dll`

A bare `./build.sh` offers to download them (accepting AMD's FidelityFX SDK licence), `--reinstall` installs them again, and `--deploy` copies them beside the deployed `larp.exe`. The loader picks FSR 4 on the AMD cards that have it, else FSR 3.1. `--fsr4-fg` additionally needs Proton's `amdxcffx64.dll` in `fsr4/` or `bin/fsr/` (see [FSR 4 frame generation](#fsr-4-frame-generation)); that driver DLL is not part of the FidelityFX SDK and `build.sh` does not fetch it.

---

## Runtime Switches

| Variable | Default | Purpose |
|---|---|---|
| `FRAME_RATE` / `options.ini` | `options.ini` / `settings.ini` | `30`, `40`, or `60` FPS cap (`LARP_FRAME_RATE`) |
| `STREAM_BUDGET` / `options.ini` | `default` | Streaming budget in MB (`--stream-budget`) |
| `SONY_PAD` (`LARP_SONY_PAD`) | `1` | Set `0` to disable direct-HID DualSense/DS4 stack |
| `DUALSENSE_RUMBLE` (`LARP_DUALSENSE_RUMBLE`) | `1` | Set `0` to disable HID motor rumble (pure 4-ch USB haptics) |
| `RUMBLE_GAIN` (`LARP_RUMBLE_GAIN`) | `1` | Sony pad motor strength multiplier, `0.5` to `8` (VIctory-xmem defaults to `2`) |
| `HAPTICS_GAIN_DB` (`LARP_HAPTICS_GAIN_DB`) | `8.0` | DualSense 4-ch USB audio haptics gain in dB |
| `SPEAKER` (`LARP_SPEAKER`) | DualSense on USB | Controller-speaker sounds (phone, GPS, cop radio, some mini-games) play on the DualSense speaker over USB instead of the TV; set `0` to keep them on the TV, or `1` to force the route before a pad is seen |
| `SPEAKER_GAIN_DB` (`LARP_SPEAKER_GAIN_DB`) | `settings.ini` (`10`) | DualSense speaker gain in dB on top of the title's mix (also "Controller speaker volume" in the F10 menu, `speaker_gain` in `settings.ini`, changed while the game runs; the variable wins over both) |
| `SPEAKER_SCANNER` (`LARP_SPEAKER_SCANNER`) | `0` | Set `1` to also play the cop scanner on the DualSense speaker (the TV keeps it) |
| `DUALSENSE_ICONS` (`LARP_DUALSENSE_ICONS`) | `auto` | PlayStation button prompts and controller picture: `auto` only when a DualSense or DualShock 4 is connected at start, `1` always, `0` never |
| `DUALSENSE_ICONS_PATH` (`LARP_DUALSENSE_ICONS_PATH`) | `data/dualsense-icons` | Folder containing `platform.ttpf` and `platform_ps5.input_icons.gfx` |
| `PHONE_PHOTO_BACK` (`LARP_PHONE_PHOTO_BACK`) | `1` | Set `0` to disable 960x536 phone-camera GPU->CPU readback |
| `RT_COPY_SRV` (`LARP_RT_COPY_SRV`) | `0` | Experimental: set `1` if ray tracing looks wrong on an AMD RDNA2 (RX 6000) card under RADV. The pass that copies triangle positions within the ray-tracing pool then reads them through a read-only view instead of the writable one. Not for other drivers: it binds one buffer as both views, which D3D12 does not allow. On an RX 6000 or Radeon PRO W6000 card (found by PCI device ID) with this unset, the launcher prints a note that names it; `0` hides the note |
| `HEAP_FIRST_LANE` (`LARP_HEAP_FIRST_LANE`) | `1` on AMD RDNA2, else `0` | In pixel shaders, scalarize non-`NonUniform` descriptor heap indices via `WaveReadLaneFirst` before clamping. Auto-enabled on AMD RDNA2 (by PCI device ID or missing `D3D12_OPTIONS22` byte-offset views); keyed in the shader cache |
| `HEAP_NONUNIFORM` (`LARP_HEAP_NONUNIFORM`) | `3e28ebd6128bd351` on AMD RDNA2, else empty | Compute shader hashes whose non-constant heap indices are marked `NonUniformResourceIndex` (`default`, `on`/`1`, `off`/`0`/`none`, or comma-separated 16-hex-digit hashes such as `default,3e7c51f5a390d0f0` for indirect light); keyed in the shader cache |
| `MESH_COUNTS` (`LARP_MESH_COUNTS`) | unset | Opt-in: set `exact` so mesh shaders with `s_sendmsg GS_ALLOC_REQ` declare their requested output counts instead of maxima; keyed in the shader cache |
| `CACHE_GC` (`LARP_CACHE_GC`) | unset (on) | Set `0` to turn off both pipeline and shader cache cleanup. Otherwise, after menu warm-up, `cache/shaders` prunes older translator build folders unused for 7 days (keeping the current and newest other build, plus a 7-day grace window for legacy flat shards) and `cache/pipelines` prunes `blobs-<host>` folders unused for 7 days; when an intact, world-populated creation list was replayed, `cache/pipelines` also prunes unseen blobs older than 7 days (or oldest unseen entries aged 24 h+ above 8 GiB), refreshing seen blobs' timestamps so active builds stay warm |
| `DSP_PASS` (`LARP_DSP_PASS`) | `4` | Phone-call DSP fix (`4` = short-IR phone streams, `0` = disabled) |
| `DSP_PASS_GAIN` (`LARP_DSP_PASS_GAIN`) | `5.0` | Phone-call DSP gain multiplier |
| `DSP_PHONE` (`LARP_DSP_PHONE`) | `300,3400` | Telephone band-pass `low,high` Hz (`0` = dry voice) |
| `WAYLAND` | `0` | Set `1` to use Wine's Wayland driver (`winewayland.drv`) instead of XWayland; needed for HDR on a Wayland desktop |
| `HDR` (`LARP_HDR`) | `auto` | HDR output: `auto` turns on when a host output reports HDR10 (Wayland driver + compositor HDR on), `on` forces it, `off` keeps SDR. `on`, and `auto` with `WAYLAND=1`, also set `DXVK_HDR=1`, without which DXVK reports no output as HDR |
| `HDR_PEAK` (`LARP_HDR_PEAK`) | `1000` | Display peak brightness in nits (swap chain metadata and the tonemapper's target) |
| `HDR_PAPER_WHITE` (`LARP_HDR_PAPER_WHITE`) | `203` | Game brightness: nits of SDR white / BT.2408 reference white |
| `HDR_UI_WHITE` (`LARP_HDR_UI_WHITE`) | paper white | Brightness of SDR interface planes and the layer's own panels |
| `HDR_TONEMAP` (`LARP_HDR_TONEMAP`) | `title` | `title`: the title tonemaps for the peak; `psychov`: RenoDX's PsychoV (test 17) replaces the final tone/output LUT in the main scene composite (experimental, see below) |
| `NVIDIA` | `1` with NVIDIA's kernel driver loaded, else `0` | NVIDIA setup for DLSS and Reflex (NGX core and dxvk-nvapi in the prefix, `DXVK_ENABLE_NVAPI=1`) |
| `NVIDIA_WINE_DLL_DIR` | `nvidia/wine` beside `libGLX_nvidia.so.0` | Folder of the NVIDIA driver's `nvngx.dll` |
| `FSR_PATH` (`LARP_FSR_PATH`) | `bin/fsr/` when present | Folder of `amd_fidelityfx_loader_dx12.dll`, `amd_fidelityfx_upscaler_dx12.dll` and `amd_fidelityfx_framegeneration_dx12.dll` (`fsr_path` in `options.ini`) |
| `DLSS_PATH` (`LARP_DLSS_PATH`) | `bin/dlss/` when present | Folder of the DLSS model `nvngx_dlss.dll` (`dlss_path` in `options.ini`) |
| `STREAMLINE_DIR` (`LARP_STREAMLINE_DIR`) | `bin/streamline/` | Folder of Streamline's `sl.interposer.dll` and its plugins, for DLSS frame generation and Reflex through it |
| `LARP_NO_NETNS` | `0` | Set `1` to disable `unshare -rn` network isolation |
| `SDL_JOYSTICK_DISABLE_UDEV` | `1` (in netns) | Watch `/dev/input` so hotplugged/woken pads reach Wine inside `unshare -rn` |

---

## HDR output

The title has native HDR (`XDisplayTryEnableHdrMode`); the layer used to answer
"disabled". Now (`crates/larp-gpu/src/hdr.rs`, `crates/larp-hle/src/modules/display.rs`):

- At device start the title asks for HDR mode. With `HDR=auto` the layer says
  "enabled" when a DXGI output reports `DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`,
  and gives the title `peak × 203 / paper white` nits as the display's tone-map
  luminance (with either tonemapper).
- The title then presents an `R10G10B10A2` plane in colour space 12 (PQ, BT.2020).
- The swap chain is made `R10G10B10A2` with `SetColorSpace1(G2084_P2020)` and HDR10
  metadata. Every present goes through one pass (`hdr/composite.hlsl`, compiled
  with dxc at build time). The pass decodes each plane by its colour space and
  scales the picture to paper white. `HDR_TONEMAP=psychov` runs in the scene composite.
  It blends SDR planes over the picture in gamma 2.2 at UI white, then encodes PQ.
  Frame generation's presents use the same pass. The layer's own panels are
  written as PQ.
- If the swap chain refuses HDR10 (`HDR=on` on X11, or a window on an SDR monitor
  while another one is in HDR mode), the same pass writes SDR: the picture's
  highlights are rolled off to SDR white and the interface keeps its own white
  (`HDR_UI_WHITE` only applies to HDR10), so a title that was told HDR is not shown
  with the wrong encoding. Saved frames (captures) of an HDR10 picture are 8-bit
  conversions of the finished frame with the same roll-off, interface included, so
  its white is saved a little below white.
- If the pass itself cannot be made (the driver refuses its pipeline; the log says
  so), the title's planes are drawn undecoded so that there is a picture at all: its
  brightness and the interface's colours are then wrong. Set `HDR=off`.

The settings menu (F10, Picture page) and `settings.ini` have **HDR output**
(auto/on/off, at the next start), **HDR tonemapper** (title/psychov), **HDR peak
brightness** and **HDR paper white**. The last three apply live: the pass and the HDR10
metadata change at the next frame. The peak the title tonemaps for is written into its
own settings block (`hdrPeakBrightness` at 0x484 with `hdrPeakBrightnessManuallyChanged`
at 0x480, checked against the expected values before anything is written) through its
settings manager. An `HDR_*` launcher variable fixes its option, and the menu then shows
it as "environment".

On KDE Plasma (Wayland) with HDR enabled in Display Settings, start the launcher with
`WAYLAND=1` in its environment (`WAYLAND=1 ./launch-linux.sh`). The launcher then turns
Wine's X11 driver off and sets `DXVK_HDR=1` (unless `HDR=off`), which `HDR=auto` needs to
find the display: seen on proton-cachyos 11, where DXVK reports no HDR output without it. PsychoV is vendored unchanged from RenoDX
(MIT, `crates/larp-gpu/src/hdr/renodx/LICENSE`).

> **PsychoV scene replacement is experimental.** The main final composite
> (`7c649c422f6208e4.pixel.hlsl`, observed in the HDR run) retains the preceding
> grading LUTs, decodes their quasi-log output (including the black offset), and applies PsychoV in place of
> the final LUT at table B +0x3e0. It returns linear ACES AP1 in nits;
> the title's later `PS_BlitHDRACES` pass handles output encoding.
> Following [mqhaji's RDR2 Vulkan integration](https://github.com/mqhaji/renodx/blob/main/src/games/rdr2vk/tonemap/tonemap.glsl),
> the title's curve supplies the brightness and contrast reference. Three
> neutral samples of the final LUT measure its output at scene midgray
> (0.18) and its logarithmic slope over the surrounding stop. PsychoV's
> input/output anchors use those values. The contrast is applied per LMS
> channel using RDR2's anchored tonal grading stage, including its flare,
> 1.2 shadow contrast and 0.98 highlight contrast. PsychoV17's separate
> luminance contrast stays neutral to avoid grading twice. This ports the
> tonal grading stage; the response and gamut mapping remain PsychoV17,
> rather than RDR2's customized PsychoV31.
> The presentation pass applies paper white once and does not apply another curve.
> Other composite variants and the analytic branch retain the title's curve.
> Exposure normalization and alternate output LUT modes still need visual validation.
> Compare `title` and `psychov` in the F10 Picture page; peak and paper white
> apply live (defaults 1000 and 203 nits). An `HDR_TONEMAP` environment override
> locks that menu choice, so leave it unset for switching during a run.

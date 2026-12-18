<p align="center">
  <img src="docs/assets/banner.svg" alt="VIcious" width="100%">
</p>

**VIcious** (`https://github.com/ligmaSec/VIcious`) is a compatibility layer for running an Xbox Series title on **Linux (via Proton/Wine)** and **native Windows 10/11 (x64)** across **Intel & AMD CPUs** and **NVIDIA & AMD Radeon GPUs** from files the user supplies.

It is forked from **mythical - larp** and **cnf's `larp`** (itself a modified fork of [VIctory](https://github.com/Marvisak/VIctory)), adding extensive performance, ray-tracing, HDR10/post-processing, map/UI, CPU/GPU portability, and native Linux/Windows usability improvements while keeping internal `larp-*` crate names, `larp.exe`, and `LARP_*` environment variables compatible with upstream `larp`.

> [!IMPORTANT]
> **This repository contains no game files, copyrighted code, or game assets.** You must provide your own copy of the title. This project is independent and is not affiliated with or endorsed by any game developer, publisher, or console vendor.

```text
VIctory (Marvisak)  ──►  larp (cnf)  ──►  mythical - larp  ──►  VIcious (ligmaSec/VIcious)
```

---

## What's Included

| Area | Summary |
|---|---|
| **Linux & Windows Support** | Linux [`start.sh`](start.sh) / [`launch-linux.sh`](launch-linux.sh) (`options.ini`, Steam Game Mode, GameMode/MangoHud, `probe` runner) and native Windows 10/11 x64 ([docs/WINDOWS-GUIDE.md](docs/WINDOWS-GUIDE.md)) with relative `D3D12\`, `dlss\`, `streamline\`, `fsr\`, and `xess\` folder discovery. |
| **NVIDIA & AMD Radeon** | Dual 1M (`*.dxil`, NVIDIA) & 2M (`*.2m.dxil`, AMD Radeon) view-heap replacement shaders with automatic DXIL `PSV0`/`SFI0` Wave32 & FP16 capability gating; vendor-gated Streamline/NGX init; patched `vkd3d-proton` for Mesa RADV, RDNA 2 fixes, RDNA 3 `--fsr4-fg`, Strix Halo UMA, DLSS/RR/FG, FSR 3.1/4, and optional XeSS. |
| **Intel & AMD CPU Scaling** | Topology-aware thread placement (`LARP_CORES=fast`) for AMD dual-CCD X3D/symmetric CPUs and Intel hybrid P+E CPUs with primary/offload starvation guards and physical-core recording-thread scaling (`LARP_SUBRENDER_WORKERS`). |
| **Display, HDR10 & Post-FX** | Native HDR10 (`WAYLAND=1` / Windows DXGI) with live brightness controls and RenoDX PsychoV; ultrawide/arbitrary resolutions, live FOV scaling, live Heat Haze modes (`on`/`off`/`enhanced`), pause-map zoom-out & POI minimization, and 120 Hz pacing. |
| **Input, Audio & Stability** | Raw 1:1 mouse, live-editable KBM bindings, menu/map mouse, live button prompts (`auto` across Xbox/PlayStation/KBM), direct-HID DualSense/DS4 support (adaptive triggers, PS5 R2 notch & rumble curve, light bar, USB haptics & speaker), telephone DSP fix, phone-camera readback fix, and shader/pipeline cache GC. |

<p align="center">
  <img src="docs/assets/architecture.svg" alt="VIcious runtime architecture" width="100%">
</p>

---

## Quick Start

### Linux (Proton / Wine)

**Easiest way (prebuilt release):** download **`VIcious-v0.1.0-linux-x64.tar.gz`** from [Releases](https://github.com/ligmaSec/VIcious/releases), extract it (requires Steam/Proton with 64-bit DXVK, `curl`/`wget`, `sha256sum`, `unzip` or `python3`, and `unshare` — **no Rust or LLVM toolchain needed**), set your game path, and run `./start.sh`:

```bash
cp options.ini.example options.ini
# Set game_dir=/path/to/your/game in options.ini (or pass GAME_DIR=...)
./start.sh --setup          # optional: download/verify runtime DLLs ahead of time
./start.sh --check-config
./start.sh
```

On a first interactive `./start.sh` run (when `deps/.licenses` does not exist yet and no native `d3dcompiler_47.dll` is installed), the launcher automatically invokes `./build.sh --deps-only` once to prompt official SDK licenses, verify SHA-256 checksums, install native 64-bit `d3dcompiler_47.dll` plus optional AMD FSR / NVIDIA DLSS / NVIDIA Streamline / Intel XeSS DLLs, remember your choices in `deps/.licenses`, and launch immediately. Use `./start.sh --prompt-licenses` to revisit declined licenses later or `./start.sh --reinstall` to refresh optional upscaler/FG DLLs.

**Building from source:**

1. **Install prerequisites:** Steam/Proton with 64-bit DXVK (e.g. Proton-CachyOS, GE-Proton, or Steam Proton), [`rustup`](https://rustup.rs/) (reads [`rust-toolchain.toml`](rust-toolchain.toml)), and `clang-cl`, `lld-link`, `llvm-lib` (typically your distro's `clang`, `lld`, and `llvm` packages), plus `curl`/`wget`, `tar`, `sha256sum`, `git`, and `unshare`.
2. **Build `larp.exe`:**
   ```bash
   ./build.sh
   ```
   On a first interactive run, `build.sh` prompts before downloading license-gated components (MSVC/Windows SDK via `xwin`, native 64-bit `d3dcompiler_47.dll` for Wine host ray tracing, and optional AMD FSR / NVIDIA DLSS / Streamline / Intel XeSS DLLs) and saves your choices in `deps/.licenses`. Use `--deps-only` (alias `--setup`) to fetch only the runtime DLLs without a build toolchain, `--prompt-licenses` to re-ask, or pass `*_ACCEPT_LICENSE=1` non-interactively (see [docs/OPTIONS.md](docs/OPTIONS.md#2-buildsh-flags--variables)).
3. **Configure & launch:**
   ```bash
   cp options.ini.example options.ini
   # Set game_dir=/path/to/your/game in options.ini (or pass GAME_DIR=...)
   ./start.sh --check-config
   ./start.sh
   ```
   Or launch directly without editing `options.ini`:
   ```bash
   GAME_DIR="/path/to/your/game" ./start.sh
   ```
4. **Update to the newest version and build it:** run `./update.sh` (or open it from your file manager) and pick an option with the arrow keys and Enter, or skip the menu with `./update.sh --yes`. It pulls from `https://github.com/ligmaSec/VIcious.git` over HTTPS, only fast-forwards (your own edits are kept), and builds when `larp.exe` is not a build of the newest commit. `./update.sh --help` lists the other options. To rebuild the source you have and launch it in one step: `./start.sh --rebuild`.

> [!NOTE]
> The first run translates and caches shaders under `cache/`, so initial loading is slower than later runs.

### Windows (Native)

**Easiest way (prebuilt release):** download **`VIcious-v0.1.0-windows-x64.zip`** from [Releases](https://github.com/ligmaSec/VIcious/releases), extract it, and double-click **`start-windows.bat`**. On first launch it prompts you to accept the official SDK licenses, verifies SHA-256 checksums, automatically installs the required Direct3D 12 Agility SDK `1.620.2` plus optional AMD FSR / Intel XeSS / NVIDIA DLSS & Streamline DLLs beside `larp.exe`, asks for your title `.exe` once, and launches the game.

**Building from source:** requires Windows 10/11 x64, Rust ([`rust-toolchain.toml`](rust-toolchain.toml)), Visual Studio 2022 C++17 Build Tools, and `dxc.exe` (from Windows 11 SDK, `DXC`, or `PATH` — see **[docs/WINDOWS-GUIDE.md](docs/WINDOWS-GUIDE.md)**):

```powershell
cargo build --release -p larp
.\start-windows.bat   # installs D3D12 Agility SDK & optional upscalers after license consent, then launches
```

---

## In-Game Controls

| Key | Action |
|---|---|
| **`F9`** | Toggle the performance overlay (FPS, frame times, VRAM) |
| **`F10`** | Toggle the settings menu (**Picture**, **Controls**, **Bindings**, **DLC**, **Untested**) |
| **`Alt+Enter`** | Toggle fullscreen |

Changes in `F10` save immediately to `settings.ini` (`data/<title-id>/settings.ini` under the Linux launcher, or `%LOCALAPPDATA%\larp\data\<title-id>\settings.ini` on direct Windows runs). Default keyboard/mouse bindings live in `bindings.ini` and can be rebound live from the `F10` **Bindings** page.

---

## Documentation

| Document | Purpose |
|---|---|
| **[docs/OPTIONS.md](docs/OPTIONS.md)** | Complete reference of all CLI flags, `build.sh` switches, `options.ini` keys, `F10` settings, and `LARP_*` runtime/diagnostic variables |
| **[docs/WINDOWS-GUIDE.md](docs/WINDOWS-GUIDE.md)** | Native Windows 10/11 setup guide: building, D3D12 Agility SDK 1.620.2, NVIDIA DLSS/Streamline, AMD Radeon FSR/2M heap, optional XeSS, CPU placement, and troubleshooting |
| **[docs/LINUX-GUIDE.md](docs/LINUX-GUIDE.md)** | Linux setup guide: PlayStation controllers, HDR10/Wayland, AMD RADV/RDNA2/RDNA3, NVIDIA/DLSS/Streamline, `d3dcompiler_47.dll`, and Steam Game Mode |
| **[docs/LAUNCHER-OPTIONS.md](docs/LAUNCHER-OPTIONS.md)** | Detailed `options.ini` parser rules, section list, and path/wrapper semantics |
| **[docs/LINUX-UMA-MLFG.md](docs/LINUX-UMA-MLFG.md)** | Opt-in AMD Strix Halo UMA `vkd3d-proton` build and ML frame-generation notes |
| **[CONTRIBUTING.md](CONTRIBUTING.md)** | Contribution rules, human supervision policy, frontier-model rule, and review bar |
| **[AGENTS.md](AGENTS.md)** | Repository map, build/test commands, and engineering invariants for coding agents ([`CLAUDE.md`](CLAUDE.md) and [`GEMINI.md`](GEMINI.md) import it) |

---

## Quick Troubleshooting

| Symptom | What to check |
|---|---|
| **Black screen in-world on AMD RADV** | Keep `no_descriptor_heap` in `VKD3D_CONFIG` (default: `dxr11,no_descriptor_heap`). |
| **Broken character faces or missing compute effects on AMD** | Check `[launcher] vkd3d-proton=patched` in `logs/play.log`; if it persists, try `VKD3D_FORCE_WAVE32=1` (Wave32). |
| **Degraded lighting / host ray tracing disabled on Wine** | Watch terminal `stderr` for a `d3dcompiler_47.dll` warning and provide a native 64-bit copy (see [docs/LINUX-GUIDE.md](docs/LINUX-GUIDE.md#native-d3dcompiler_47dll-host-ray-tracing)). |
| **Ray tracing artifacts on AMD RDNA 2 (RX 6000)** | Try `RT_COPY_SRV=1 ./start.sh` (experimental RADV workaround). |
| **HDR does not activate on Linux** | Run `WAYLAND=1 ./start.sh` with compositor HDR enabled and a `dxc`-built binary; if colors look wrong from a pipeline error, set `HDR=off`. |
| **DualSense speaker / USB haptics silent** | Both require a **USB** connection (Bluetooth has no USB audio) and `/dev/hidraw*` read/write permissions. |
| **Immediate exit with no `larp` header in log** | Test once with `LARP_NO_NETNS=1 ./start.sh` (do not keep network isolation off permanently). |
| **Need to verify GPU/Vulkan/FSR/controller setup** | Run `./start.sh probe env` (or `dxgi`, `wave`, `fsr`, `controller`) after `bash tools/probe/build.sh`. |

When reporting an issue, attach `logs/play.log`.

---

## Credits & License

- **mythical - larp** contributors — Linux/Proton, RADV, HDR10, and PlayStation input fork (GPL-3.0-or-later).
- **cnf** — Creator of the parent `larp` repository (GPL-3.0-or-later).
- **[VIctory](https://github.com/Marvisak/VIctory)** by Marvisak and contributors — Upstream base project (GPL-3.0-or-later).
- **[XCL](https://github.com/ivall/xcl)** by ivall and contributors — Behavioral reference (GPL-2.0-only); fixes inspired by it were written anew.
- **[VIctory-xmem](https://github.com/lobomfz/VIctory-xmem)** — Reference/port source for DualSense speaker routing, PS5 R2 vehicle notch, and PS5 rumble curve.
- **[vkd3d-proton](https://github.com/HansKristian-Work/vkd3d-proton)** — Prebuilt patched D3D12 DLLs in [`vkd3d-proton/`](vkd3d-proton/) and [`vkd3d-proton-strix-halo/`](vkd3d-proton-strix-halo/) (LGPL-2.1; see `LICENSE` in each folder).
- **[RenoDX](https://github.com/clshortfuse/renodx)** — Vendored experimental PsychoV tonemapper (MIT; see [`crates/larp-gpu/src/hdr/renodx/LICENSE`](crates/larp-gpu/src/hdr/renodx/LICENSE)).

Licensed under **GPL-3.0-or-later**. See [LICENSE](LICENSE).

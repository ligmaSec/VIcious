# Native Windows Guide

Step-by-step guide to building and running **VIcious** natively on **Windows 10 / 11 (x64)** across **Intel/AMD CPUs** and **NVIDIA / AMD Radeon / Intel Arc GPUs**. For the complete list of CLI flags, `F10` settings, and `LARP_*` environment variables, see [docs/OPTIONS.md](OPTIONS.md).

> [!IMPORTANT]
> **This repository contains no proprietary game files or closed-source vendor SDK DLLs.** You must supply your own copy of the title. For the easiest setup, run **`start-windows.bat`** — it prompts you to accept the official SDK licenses once, verifies SHA-256 checksums, installs the required Direct3D 12 Agility SDK and optional upscaler DLLs automatically, remembers your game executable, and launches `larp.exe`.

---

## Quick Start (Prebuilt Release — Recommended)

1. Download **`VIcious-v0.1.0-windows-x64.zip`** from the [Releases page](https://github.com/ligmaSec/VIcious/releases) and extract it anywhere.
2. Double-click **`start-windows.bat`** (or drag-and-drop your title `.exe` onto it):
   - Prompts you to accept the official **Microsoft Direct3D 12 Agility SDK `1.620.2`** license and automatically installs `D3D12\D3D12Core.dll` beside `larp.exe` (SHA-256 + PE64 verified).
   - Optionally prompts for **AMD FidelityFX FSR `2.4.0`** (all GPUs), **Intel XeSS `3.0.2`** (all GPUs), and — when an NVIDIA GPU is detected — **NVIDIA DLSS `310.9.16`** + **Streamline `2.14.16`**. Choices are remembered in `deps\.licenses` (re-ask anytime with `start-windows.bat --prompt-licenses`, or run setup only with `start-windows.bat --setup`).
   - Opens a file picker on first run to select your title `.exe` and saves it to `game-exe.txt` (kept separate from Linux's `game-dir.txt`), so every future double-click launches straight into the game.

*(Prefer to build from source or place DLLs manually? Follow the manual steps below.)*

---

## 1. Prerequisites (Building from Source)

1. **Windows 10 (22H2+) or Windows 11 (x64)** with an up-to-date GPU driver supporting **Direct3D 12 Shader Model 6.6**, **Enhanced Barriers**, and **DXR 1.1** (NVIDIA RTX 20/30/40/50, AMD Radeon RX 6000/7000/9000, or Intel Arc).
2. **Visual Studio 2022 Build Tools** (or Visual Studio 2022) with:
   - **Desktop development with C++** (MSVC v143 x64/x86 build tools)
   - **Windows 11 SDK** (provides `dxc.exe` under `C:\Program Files (x86)\Windows Kits\10\bin\<version>\x64\dxc.exe`)
3. **Rust** via [`rustup`](https://rustup.rs/) (automatically installs the toolchain pinned in [`rust-toolchain.toml`](../rust-toolchain.toml)).
4. **Git for Windows**.

---

## 2. Clone & Build

Open a **Developer PowerShell for VS 2022** (or standard PowerShell with `cargo` and `git` on `PATH`):

```powershell
git clone https://github.com/ligmaSec/VIcious.git
cd VIcious
cargo build --release -p larp
```

What the build does automatically:
- Compiles `target\release\larp.exe` (universal `x86-64` / AVX2+ compatible with modern Intel and AMD CPUs).
- Locates `dxc.exe` automatically from `DXC`, the newest Windows Kits `bin\*\x64\dxc.exe`, or `PATH`, and compiles:
  - The native HDR10 present shader (`crates\larp-gpu\src\hdr\composite.hlsl`).
  - All replacement shaders into `target\shader-replace\`, producing **both**:
    - **1M portable view-heap variants** (`*.dxil`, `*.packed.dxil`) for NVIDIA and tier 1/2 GPUs.
    - **2M uncapped view-heap variants** (`*.2m.dxil`, `*.packed.2m.dxil`) for AMD Radeon GPUs.
- Exports the Direct3D 12 Agility SDK symbols (`D3D12SDKVersion = 620`, `D3D12SDKPath = .\D3D12\`).

> [!TIP]
> If `dxc.exe` is not detected automatically, download the latest [DirectXShaderCompiler release](https://github.com/microsoft/DirectXShaderCompiler/releases) and set `$env:DXC = "C:\path\to\dxc.exe"` before running `cargo build --release -p larp`.

---

## 3. Required: Direct3D 12 Agility SDK (`D3D12\`)

`larp.exe` requires **Microsoft Direct3D 12 Agility SDK 1.620.2** (`D3D12_SDK_VERSION = 620`, needed for `ID3D12Device15` byte-offset buffer views that stock Windows 11 24H2 does not ship). Without it, `D3D12CreateDevice` fails at startup.

1. Download **`Microsoft.Direct3D.D3D12`** version **`1.620.2`** from [nuget.org/packages/Microsoft.Direct3D.D3D12/1.620.2](https://www.nuget.org/packages/Microsoft.Direct3D.D3D12/1.620.2) (a `.nupkg` is a standard `.zip` archive).
2. Extract `build\native\bin\x64\D3D12Core.dll` (and optionally `d3d12SDKLayers.dll`) into a `D3D12\` folder **right beside `larp.exe`**:

```text
target\release\
├── larp.exe
└── D3D12\
    ├── D3D12Core.dll
    └── d3d12SDKLayers.dll   (optional, for debug layer)
```

*(When running from `target\release\`, `larp.exe` automatically discovers `target\shader-replace\` one level up (`..\shader-replace\`). If you copy `larp.exe` to a standalone folder, also copy `target\shader-replace\` as `shader-replace\` beside `larp.exe`, or point `LARP_SHADER_REPLACE` at it.)*

---

## 4. Optional: Upscalers & Frame Generation

Drop the optional vendor DLLs into subfolders beside `larp.exe` — **no environment variables are required** (explicit `LARP_DLSS_PATH`, `LARP_STREAMLINE_DIR`, and `LARP_FSR_PATH` still override if set):

```text
<folder containing larp.exe>\
├── larp.exe
├── bindings.ini             (optional custom KBM bindings override; defaults are embedded)
├── D3D12\
│   └── D3D12Core.dll        (REQUIRED — Agility SDK 1.620.2)
├── shader-replace\          (only needed if moved out of target\release\)
├── dlss\                    (optional — NVIDIA RTX)
│   ├── nvngx_dlss.dll
│   └── nvngx_dlssd.dll      (optional — DLSS Ray Reconstruction)
├── streamline\              (optional — NVIDIA RTX DLSS Frame Generation)
│   ├── sl.interposer.dll
│   ├── sl.common.dll
│   ├── sl.dlss_g.dll
│   ├── sl.reflex.dll
│   ├── sl.pcl.dll
│   └── nvngx_dlssg.dll
├── fsr\                     (optional — AMD Radeon FSR 3.1/4 & FSR FG; also works on NVIDIA/Intel)
│   ├── amd_fidelityfx_loader_dx12.dll
│   ├── amd_fidelityfx_upscaler_dx12.dll
│   └── amd_fidelityfx_framegeneration_dx12.dll
└── xess\                    (optional — Intel Arc / any SM 6.4+ GPU, XeSS SDK 3.0.2)
    ├── libxess.dll
    ├── libxess_fg.dll
    └── libxell.dll
```

### GPU Notes

At startup `larp.exe` probes whether the host D3D12 adapter accepts an uncapped 2M shader-visible view heap (`2,097,152` descriptors) or caps at the portable 1M limit (`1,000,000` descriptors), selects the matching `*.2m.dxil` or `*.dxil` replacement shaders, and validates each container's `PSV0`/`SFI0` Wave32 and native-16-bit requirements against the adapter automatically.

- **NVIDIA (RTX 20/30/40/50):** Typically caps view heaps at 1M (`*.dxil`) with Wave32 replacements. Place `nvngx_dlss.dll` in `dlss\` for DLSS Super Resolution, `nvngx_dlssd.dll` in `dlss\` for DLSS Ray Reconstruction, and matching Streamline 2.x DLLs in `streamline\` for DLSS Frame Generation + Reflex.
- **AMD Radeon (RX 6000 / 7000 / 9000):** Typically accepts the 2M view heap (`*.2m.dxil`); NVIDIA Streamline/NGX init is skipped automatically on non-NVIDIA adapters. Place AMD FidelityFX DX12 DLLs in `fsr\` for FSR 3.1/4 upscaling and FSR Frame Generation. RDNA 2 (RX 6000) hardware workarounds are auto-detected by PCI device ID / capability probe.
- **Intel Arc (A-series / B-series):** Selects whichever 1M/2M heap layout the driver accepts, checks Wave32/FP16 container capabilities against `D3D12_OPTIONS1`/`OPTIONS4`, skips NVIDIA Streamline/NGX, and supports Intel XeSS (`xess\`) and AMD FSR (`fsr\`).

### CPU Notes (Intel & AMD)

- Default thread placement (`LARP_CORES=fast`) automatically detects:
  - **AMD Ryzen Dual-CCD X3D (7900X3D/7950X3D/9900X3D/9950X3D):** Pins title and frame threads to the 3D V-Cache CCD and offloads heavy background work (shader compilation, cache writes, DirectStorage decompression, audio decoding) to the second CCD.
  - **AMD Ryzen Symmetric Dual-CCD (7900X/7950X/9900X/9950X):** Isolates title threads to one 6–8 core CCD and offloads background workers to the other.
  - **Intel Hybrid P+E CPUs (12th–15th Gen Core / Core Ultra):** Pins title and frame threads to P-cores (when ≥ 4 P-cores and ≥ 2 E-core threads are available) and offloads background work to E-cores; small hybrid configs (e.g., 2P+8E laptops) stay unbound automatically to avoid starving recording threads.
  - **Single-CCD / Uniform 4–8 core Intel & AMD CPUs:** Stays unbound and automatically caps recording worker threads to your available physical core count (`5`–`8`, overrideable with `LARP_SUBRENDER_WORKERS`).

---

## 5. Launch & In-Game Controls

```powershell
.\target\release\larp.exe run "C:\path\to\game\<title-exe>" --execute
```

Optional first-run environment overrides (PowerShell):
```powershell
$env:LARP_FRAME_RATE = "60"     # 30, 40, 60, 90, or 120 (omit to use settings.ini / title default)
$env:LARP_LOG = "info"          # diagnostic logging level
.\target\release\larp.exe run "C:\path\to\game\<title-exe>" --execute
```

| Key | Action |
|---|---|
| **`F9`** | Cycle configured performance HUD views (and off) |
| **`F10`** | Toggle in-game settings menu (**Picture**, **Controls**, **Keys**, **DLC**, **Untested**, **HUD**, **Restart/Quit**) |
| **`Alt+Enter`** | Toggle borderless monitor coverage / previous window state |

- **Settings:** `%LOCALAPPDATA%\larp\data\<title-id>\settings.ini` (edited live through `F10`).
- **Persistent saves:** `%LOCALAPPDATA%\larp\data\<title-id>\` (override the data root with `LARP_DATA_DIR`).
- **Keyboard/mouse bindings:** Default KBM bindings are embedded in `larp.exe`. Lookup order is `LARP_BINDINGS` (or legacy `DARNER_MNK_BINDINGS`), then `bindings.ini` beside `larp.exe`, then `<LARP_DATA_DIR>\bindings.ini` (when `LARP_DATA_DIR` is set), else `bindings.ini` in the working directory (auto-written with built-in defaults if missing and editable live from the `F10` **Keys** page).
- **Shader & pipeline caches:** `%LOCALAPPDATA%\larp\cache\` (the first launch translates shaders and warms caches, so initial loading takes longer than subsequent launches).
- **HDR10:** Enable Windows HDR in **Settings → System → Display → Use HDR**, then configure HDR brightness / RenoDX PsychoV in the `F10` **Picture** menu.

---

## 6. Windows Troubleshooting

| Symptom | Cause & Fix |
|---|---|
| **`no host D3D12 device` on startup** | Missing `D3D12\D3D12Core.dll` beside `larp.exe`. Extract Agility SDK **1.620.2** (`Microsoft.Direct3D.D3D12`) into `D3D12\` next to `larp.exe`. |
| **`no replacement shaders`** | Missing `shader-replace\` folder. When moving `larp.exe` out of `target\release\`, copy `target\shader-replace\` beside `larp.exe` (or set `LARP_SHADER_REPLACE`). |
| **HDR unavailable (`HDR present pass not compiled`)** | `dxc.exe` was not found during `cargo build`. Install Windows 11 SDK or set `$env:DXC` to `dxc.exe` and rebuild. |
| **DLSS / FSR / XeSS says `not there`** | Check that the vendor DLLs are placed in `dlss\`, `streamline\`, `fsr\`, or `xess\` beside `larp.exe` (or point `LARP_DLSS_PATH` / `LARP_STREAMLINE_DIR` / `LARP_FSR_PATH` at them). |
| **NGX `0xbad00005` or `0xbad0000c` on NVIDIA** | `nvngx_dlss.dll` and `nvngx_dlssg.dll` (or your NVIDIA driver) are from mismatched releases; update both DLLs and driver together. |
| **Want to force a specific CPU core policy** | Set `$env:LARP_CORES = "free"` (unbound) or `"fast"` (default auto-topology) before launching. |

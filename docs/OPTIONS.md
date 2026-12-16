# Flags, Switches & Options Reference

Comprehensive reference for every CLI flag, build switch, Linux launcher variable, `options.ini` key, `F10` / `settings.ini` option, and `LARP_*` runtime/diagnostic environment variable in **VIcious**.

> **Precedence under `launch-linux.sh` / `start.sh`:** CLI flags (`--game-dir`, `--fsr4-fg`, etc.) > inherited environment > `options.ini` > defaults.
>
> **Pass-through rule:** Any inherited `LARP_*` environment variable reaches `larp.exe` unless the same option's short name is set to a non-empty value in the environment (`SONY_PAD` wins over `LARP_SONY_PAD`) or the launcher replaces it by the launcher itself (`LARP_CACHE_DIR`, `LARP_DATA_DIR`, path-converted `LARP_DLSS_PATH`, `LARP_STREAMLINE_DIR`, `LARP_FSR_PATH`, `LARP_ANR_PATH`, `LARP_SDL_PATH`, `LARP_BINDINGS`, `LARP_DUALSENSE_ICONS_PATH`, plus `LARP_DUALSENSE_ICONS`, `LARP_OWNED_DURABLES`, `LARP_FRAME_RATE`, and internal `LARP_RELAUNCHED_FROM`). Unmanaged path variables (e.g. `LARP_CAPTURE`, `LARP_AFTERMATH_PATH`, `LARP_INPUT_SCRIPT`) pass verbatim and must already be Windows-usable paths. `options.ini` never overrides an inherited `LARP_*` variable: for the short-name keys the launcher hands to the title as `LARP_<name>` (`shader_opt`, `mesh_edge_flags`, `sony_pad`, `dualsense_*`, `haptics_*`, `pad_effects_log`, `phone_photo_back`, `dsp_*`, `show_all_vendor_features`), an inherited `LARP_<name>`, even an empty one, wins over the INI and is checked like the short name (an invalid value stops the launch).
>
> **Environment vs. `options.ini`:** Most short aliases (`RESOLUTION`, `HDR*`, `RUMBLE_GAIN`, `SPEAKER*`, `PROMPTS`, `NATIVE_MOUSE`, `BINDINGS*`, `CACHE_GC`, `HEAP_*`, `MESH_COUNTS`, `RT_COPY_SRV`, `BARRIER_PFP_SYNC`, `RDNA2_MESA_FIX`, `FSR_FG_PROXY`, etc.) are **environment-only** — putting an unaccepted key in `options.ini` aborts launch with `unknown option`. Keys accepted in `options.ini` are explicitly tagged **`ini:`** below. `FSR_PATH`, `ANR_PATH`, `DLSS_PATH` and `STREAMLINE_DIR` are read from the environment like `SDL_PATH` (short name first, then the `LARP_*` name), as Linux paths. `STREAMLINE_DIR` is also where `build.sh` puts Streamline's DLLs, so one setting serves both.
>
> **Legacy compatibility fallbacks:** Several modules still accept legacy `VICTORY_*` or `DARNER_*` fallbacks (such as `DARNER_MNK_BINDINGS`, `DARNER_BINDINGS_ONLY`, `DARNER_NATIVE_MOUSE`) for migration compatibility; prefer the canonical `LARP_*` names below.

---

## 1. `larp.exe` CLI Commands & Flags

| Command | Flags | Purpose |
|---|---|---|
| `larp run <exe> --execute` | `--console <series-x\|series-s>` (default `series-x`), `--stream-budget <MB>`, `--card-budget <MB>`, `--unimplemented <trap\|zero>` (default `trap`), `--strict`, `-- <title_args...>` | Prepare, map, bind, and (with `--execute`) run the title executable. `--stream-budget` lowers the title's streaming memory budget (values at/above the title's own do nothing). `--card-budget` caps the card memory budget the layer reports when lower than system budget. |
| `larp inspect <file>` | `--imports`, `--exports` | Summarize a PE32+ image (headers, sections, TLS, build ID, imports/exports). |
| `larp census [paths...]` | `--strict`, `--missing` | Aggregate imports across PE images (defaults to `LARP_GAME_DIR`) and report runtime coverage. |
| `larp lib-exports <lib>` | `--list` | List `dll!export` pairs from a COFF import library. |
| `larp shader-info [paths...]` | `--verbose`, `--disasm` | Locate shader containers (and uncompressed archive entries) and inspect/disassemble them. |
| `larp translate [paths...]` | `--validate`, `--pipelines`, `--list`, `--jobs <N>` | Run shaders through the translator (`--validate` checks DXIL via `dxil.dll`; `--pipelines` creates host D3D12 pipelines). |
| `larp config` | — | Print resolved `LARP_GAME_DIR`, `LARP_CACHE_DIR`, `LARP_DATA_DIR` and verify the repo write-guard policy. |
| `larp nvprofile` | — | Configure NVIDIA's shader-heap driver profile setting (`0` set, `1` failed, `2` needs admin, `3` nothing to do). |
| `larp --version` / `-h`, `--help` | — | Print package version with embedded build stamp (`<commit>`, `<commit>-dirty`, or `unknown`), or CLI help. |

---

### Offline pipeline preparation

`larp.exe warm [--from-game] [--jobs 4] [--limit N]` uses the selected host adapter and gameplay cache without launching the title. Use `./start.sh warm --from-game` on Linux. Unset `LARP_SKIP_PIPELINES`. The command prepares first-draw bindings. Ordinary startup may also prepare plain variants when constant buffers are enabled. Run with the same driver, D3D12 libraries, shader replacements, environment and cache directory as gameplay. Close any running session using that cache first. Use 1–16 workers. A limit counts unique recipes, including quad variants.

With `--from-game`, the tool scans the installed shader archive and executable in `LARP_GAME_DIR` for supported native compute programs, then replays any local recipes. Without it, only recorded recipes are replayed. A fresh installation needs one normal run to learn graphics state and draw combinations. The command never imports third-party recipes, marks the world as loaded or skips normal startup validation. Failed creations and missing or unwritten blobs return an error. Re-running can reuse successful entries.

Warming reads `reflection_stability` from the title's `settings.ini`. The filter is on by default even if the file is absent. The Linux launcher supplies `LARP_GAME_DIR` and `--safe warm` uses the stock filter. For standalone replay without `LARP_GAME_DIR`, the tool uses the only title settings file in the data directory. If several titles have settings, it uses defaults and prints a warning.

## 2. `build.sh` Flags & Variables

### CLI Flags

| Flag | Purpose |
|---|---|
| `--diag` | Build the `diag` profile (`--features diagnostics`, enables `F7`/`F8` capture/recording and extra debug checks) into `target/x86_64-pc-windows-msvc/diag/larp.exe`. |
| `--deploy <dir>` | Install `larp.exe`, its replacement shaders (`shader-replace/`, replaced as a whole) and `d3dcompiler_47.dll` and installed `fsr/`, `dlss/`, `streamline/` and `xess/` folders if present into `<dir>`. |
| `--reinstall` | Re-download/reinstall the optional FSR, DLSS, Streamline and XeSS DLLs. |
| `--prompt-licenses` | Ask interactive license prompts again, even if previously declined in `deps/.licenses`. |
| `-h`, `--help` | Print build script usage and exit. |

### Environment Variables

| Variable | Default | Purpose |
|---|---|---|
| `PROFILE` | `release` | Build profile: `release` or `diag`. |
| `TARGET_CPU` | `x86-64-v3` | LLVM target CPU passed to `rustc -C target-cpu=<cpu>` (validated against `^[a-zA-Z0-9][a-zA-Z0-9._-]*$`; e.g. `x86-64-v4`, `znver5`, `native` for local-machine builds). |
| `CARGO_TARGET_DIR` | `./target` | Override Cargo target directory. |
| `MSVC_SDK` | `./deps/msvc` | Existing MSVC + Windows SDK sysroot in `--use-winsysroot-style` layout (also checks `../deps/msvc`, `../../deps/msvc`). |
| `XWIN_ACCEPT_LICENSE` | prompt | `1` accepts the Microsoft license and downloads the SDK via `xwin`; `0` never downloads (same as `MSVC_SDK_FETCH=0`). |
| `MSVC_SDK_FETCH` | `1` | Set `0` to disable automatic SDK download. |
| `XWIN` / `XWIN_VERSION` / `XWIN_CACHE_DIR` | auto / `0.10.0` / `./cache/xwin` | Custom `xwin` binary, release version, or download cache. |
| `DXC` | auto | Explicit `dxc` compiler path (must support HLSL 2021 for HDR). |
| `DXC_FETCH` | `1` | Set `0` to disable automatic DXC `v1.10.2611` download (`x86_64` Linux only). |
| `DXC_DIR` | `./deps/dxc` | Directory for downloaded or manual local Linux DXC (`bin/dxc` + `lib/libdxcompiler.so`). |
| `SHADER_REPLACE_DIR` | auto | Precompiled `shader-replace/` directory when building without `dxc` (SDR only). Requires a matching `.sources.sha256` manifest generated from the same sources, sidecars, shared headers, and `apps/larp/build.rs`; missing, mismatched, or outdated DXIL requires a working compiler. |
| `D3DCOMPILER_ACCEPT_LICENSE` | prompt | `1` extracts native x64 `d3dcompiler_47.dll` from `Microsoft.Windows.SDK.CPP`; `0` refuses (stops unless `D3DCOMPILER_FETCH=0`). |
| `D3DCOMPILER_FETCH` | `1` | Set `0` to allow building without `d3dcompiler_47.dll` when none is found. |
| `D3DCOMPILER_DIR` | `./deps` | Build destination for `d3dcompiler_47.dll`. |
| `D3DCOMPILER_47` | unset | Path to an existing native 64-bit `d3dcompiler_47.dll`. |
| `D3DCOMPILER_VERSION` | `10.0.26100.7705` | `Microsoft.Windows.SDK.CPP` NuGet version (a custom version also requires `D3DCOMPILER_SHA256`). |
| `FSR_ACCEPT_LICENSE` / `DLSS_ACCEPT_LICENSE` / `STREAMLINE_ACCEPT_LICENSE` / `XESS_ACCEPT_LICENSE` | prompt | `1` accepts the respective vendor license and downloads the optional `F10` runtime DLLs; `0` skips. |
| `XESS_DIR` | `./bin/xess` | Source and installation directory for Intel XeSS SDK 3.0.2. Deployment includes SR, FG, XeLL and both notices. Existing manual sets are preserved unless `--reinstall` is requested. |
| `FSR_DIR` / `DLSS_DIR` / `STREAMLINE_DIR` | `./bin/fsr`, `./bin/dlss`, `./bin/streamline` | Build-time fetch destinations for AMD FidelityFX (`2.4.0`), NVIDIA DLSS (`310.9.16`), and NVIDIA Streamline (`2.14.16`) DLLs. *(Note: `STREAMLINE_DIR` in the environment is also the folder the launcher loads Streamline from.)* |
| `FSR_VERSION` / `DLSS_VERSION` / `STREAMLINE_VERSION` | `2.4.0` / `310.9.16` / `2.14.16` | Override fetched SDK release versions (matching SHA-256 overrides required if changed). |

### `start-windows.bat` / `start-windows.ps1` (Native Windows Setup & Launcher)

`start-windows.bat` launches `start-windows.ps1` in STA PowerShell (`-STA -NoProfile -ExecutionPolicy Bypass`) to verify/install required and optional Windows runtime DLLs beside `larp.exe` after explicit license consent (remembered in `deps\.licenses`) and run the title.

| Flag / Variable | Aliases / Default | Purpose |
|---|---|---|
| `[path\to\title.exe]` | saved in `game-exe.txt` | Optional title executable path (also supports drag-and-drop onto `start-windows.bat`). Precedence: CLI argument > `LARP_GAME_EXE` > `game-exe.txt` > interactive file picker (uses Linux `game-dir.txt` as initial folder if present, without overwriting it). |
| `-SetupOnly` | `-setup`, `--setup` | Download/verify runtime DLLs and exit without launching `larp.exe`. |
| `-PromptLicenses` | `-prompt-licenses`, `--prompt-licenses` | Re-prompt for all SDK license agreements even if previously declined in `deps\.licenses`. |
| `-Reinstall` | `-reinstall`, `--reinstall` | Re-install pinned runtime DLLs even if already present. |
| `-AllVendors` | `-all-vendors`, `--all-vendors` | Offer NVIDIA DLSS and Streamline prompts even when no NVIDIA GPU is detected. |
| `-ShowHelp` | `-h`, `-help`, `--help` | Print Windows launcher usage and exit. |
| `AGILITY_ACCEPT_LICENSE` | prompt | `1` accepts the Microsoft Direct3D 12 Agility SDK `1.620.2` license (`D3D12\D3D12Core.dll` + `d3d12SDKLayers.dll`, required on Windows); `0` declines. |
| `FSR_ACCEPT_LICENSE` / `XESS_ACCEPT_LICENSE` / `DLSS_ACCEPT_LICENSE` / `STREAMLINE_ACCEPT_LICENSE` | prompt | `1` accepts and installs the respective pinned optional SDK beside `larp.exe` (`fsr\`, `xess\`, `dlss\`, `streamline\`); `0` skips. |
| `LARP_GAME_EXE` | unset | Path to the title executable on Windows (overrides `game-exe.txt`). |

### `update.sh`

`./update.sh` fetches the checked-out branch from `https://github.com/ligmaSec/VIcious.git` over HTTPS (or from Radicle when `LARP_UPDATE_RID` is explicitly set), fast-forwards it, checks that the updated files match the new commit, and runs `build.sh` when `larp.exe` is not a build of that commit (deploying into `bin/` when `bin/larp.exe` exists). On the default GitHub upstream (and on `main` everywhere) it is strictly fast-forward only and never rebases, resets, or stashes; only non-`main` test branches fetched from an explicitly configured Radicle RID (or its explicit non-default `LARP_UPDATE_URL` mirror) can reset dropped upstream test commits (commits recorded by `update.sh` or reachable from a configured remote, never local unpushed commits). Without arguments it shows a menu (arrow keys and Enter) that comes back after each action, and **Branches** lists published branches and switches to the one chosen. Started from a file manager, it opens a terminal for that menu.

| Flag / Variable | Purpose |
|---|---|
| `--yes` | Update and build without the menu. |
| `--check` | Only report whether an update is waiting (exit `0` up to date, `10` update waiting). |
| `--no-build` | Update the source only. |
| `--rebuild` | Build even when `larp.exe` already matches. |
| `NO_COLOR` | Set to any non-empty value for output without colour. On a terminal the output is coloured, long text is wrapped to the window and lists are chosen from with the arrow keys; output that goes to a pipe or a file, or to a `TERM=dumb` terminal, is plain text with numbered lists. |
| `LARP_UPDATE_URL` / `LARP_UPDATE_RID` / `LARP_UPDATE_NID` | Git upstream URL (default `https://github.com/ligmaSec/VIcious.git`), plus optional opt-in Radicle repository id and delegate id (unset by default). |

---

## 3. `start.sh` / `launch-linux.sh` Flags & `options.ini`

`start.sh` `exec`s `launch-linux.sh "$@"`. See [docs/LAUNCHER-OPTIONS.md](LAUNCHER-OPTIONS.md) for full `options.ini` syntax, valid sections (`launcher`, `environment`, `mesa`, `proton`, `vkd3d`, `fsr`, `controller`, `overlay`, `gamemode`), and quoting rules.

### CLI Flags

| Flag / Command | Purpose |
|---|---|
| `--game-dir <path>` | Game folder path (overrides `GAME_DIR`, `options.ini`, `game-dir.txt`). |
| `--options <path>` | Use a custom `options.ini` file. |
| `--check-config` | Parse, validate, and print effective config without starting Wine or the game. |
| `--rebuild` | Run `build.sh` first (deploying into `bin/` if `bin/larp.exe` exists), then launch that build. Incompatible with `LARP_EXE`. |
| `--fsr4-fg` | Enable FSR 4 frame generation (`FSR4_FG=1`, `FSR4_UPGRADE=1`, `DXIL_SPIRV_CONFIG=wmma_rdna3_workaround`, left out when the game surely plays on RDNA 4, see the Linux guide; `FSR4_FG_FP8_EMULATION=1` or `0` forces it on or off; requires 64-bit `amdxcffx64.dll` in `fsr4/` or `bin/fsr/`). |
| `probe [cmd] [args...]` | Run `bin/larp-probe.exe` (built via `bash tools/probe/build.sh`) inside the same Proton/prefix/driver setup (`help`, `env`, `dxgi`, `wave`, `copy`, `copy-queue`, `fsr`, `fg [401\|402] [w h]`, `controller`). Logs to `logs/probe-*.log`. |
| `-h`, `--help` | Print launcher usage and exit. |

### Launcher & Driver Variables

| Variable (`ini:` if accepted in `options.ini`) | Default | Purpose |
|---|---|---|
| `GAME_DIR` (`ini: game_dir`) | `game-dir.txt` | Path to the user's game folder. |
| `PROTON` (`ini: proton`) | auto-detect | Proton root directory (auto-detects Proton-CachyOS, GE-Proton, Steam Proton). |
| `CONSOLE` (`ini: console`) | `series-x` | Target console profile: `series-x` or `series-s`. |
| `STREAM_BUDGET` (`ini: stream_budget`) | `default` | Positive MB count passed to `--stream-budget`, or `default`. |
| `INTRO` (`ini: intro`) | `0` | `0` passes `-skipToIIS`; `1` plays the intro. |
| `GAMEMODE` (`ini: gamemode`, `gamemoderun`) | `0` | `1` wraps Wine in `gamemoderun` (uses `gamemode-session.sh` when combined with `unshare -rn`). |
| `MANGOHUD` (`ini: mangohud`) | `0` | `1` wraps Wine in `mangohud`. |
| `WAYLAND` *(env only)* | `0` | `1` uses Wine's Wayland driver (`winewayland.drv`); required for HDR on Wayland (falls back to X11 if `WAYLAND_DISPLAY` or `winewayland.so` is absent). |
| `DISABLE_WINE_HDR_COLORSPACE_LAYER` *(env only)* | `0` | Set `1` to skip enabling GE-Proton's `WINE_HDR_COLORSPACE_LAYER` under `WAYLAND=1`. |
| `VKD3D_DIR` (`ini: vkd3d_dir`) | `vkd3d-proton/` | Folder with 64-bit `d3d12.dll` + `d3d12core.dll`, or `proton` for Proton's stock DLLs. |
| `VKD3D_FORCE_WAVE32` (`ini: VKD3D_FORCE_WAVE32`) | unset (the card's widest wave: 64 on AMD, 32 on NVIDIA) | Set `1` to force Wave32: caps `WaveLaneCountMax` to 32 (when `minSubgroupSize <= 32`) and requests minimum subgroup size when `maxSubgroupSize > 32` (requires patched `vkd3d-proton`). |
| `VKD3D_CONFIG` (`ini: VKD3D_CONFIG`) | `dxr11` (NVIDIA), `dxr11,no_descriptor_heap` (AMD/other) | `vkd3d-proton` config flags (`no_descriptor_heap` avoids a black screen on RADV + vkd3d-proton 3.2; omitted on NVIDIA where `VK_EXT_descriptor_buffer` causes Xid 13 MMU faults). An explicit value replaces the default. For diagnostic runs on RADV, use `dxr11,no_descriptor_heap,fault` to preserve the heap path. On hybrid systems, follows the selected Vulkan adapter (`VKD3D_FILTER_DEVICE_NAME`, `MESA_VK_DEVICE_SELECT`, `VK_DRIVER_FILES`/`VK_ICD_FILENAMES`/`VK_LOADER_DRIVERS_SELECT`, `DRI_PRIME`) before falling back to `NVIDIA`. |
| `VKD3D_DEBUG` (`ini: VKD3D_DEBUG`) | `err` | `vkd3d-proton` log verbosity. |
| `VKD3D_STRIX_HALO_UMA` (`ini: VKD3D_STRIX_HALO_UMA`) | `0` | `1` selects `vkd3d-proton-strix-halo/` and enables the experimental AMD Strix Halo (`1002:1586`) UMA patch (see [docs/LINUX-UMA-MLFG.md](LINUX-UMA-MLFG.md)). `0` suppresses the hardware note. |
| `NVIDIA` *(env only)* | `auto` (`1` if kernel driver loaded) | `auto`, `1`, or `0`: syncs host NVIDIA NGX core (`_nvngx.dll`/`nvngx.dll`) and Proton's `dxvk-nvapi` (`nvapi64.dll`/`nvofapi64.dll`) + `DXVK_ENABLE_NVAPI=1`. |
| `NVIDIA_WINE_DLL_DIR` *(env only)* | `nvidia/wine` beside `libGLX_nvidia.so.0` | Override directory containing the NVIDIA driver's Wine NGX DLLs. |
| `FSR4_FG` (`ini: fsr4_fg`) | `0` | Same as `--fsr4-fg`. |
| `FSR4_FG_FP8_EMULATION` (`ini:` exact name) | `auto` | With `--fsr4-fg`: `1` always sets `DXIL_SPIRV_CONFIG=wmma_rdna3_workaround` (FP8 emulated), `0` never does (and unsets an inherited one), `auto` leaves it out only when the game surely plays on RDNA 4: every AMD GPU is RDNA 4, or `MESA_VK_DEVICE_SELECT=1002:<device id>!` names one (`DRI_PRIME` overrides that). Integrated AMD graphics do not count unless `DRI_PRIME` or another `MESA_VK_DEVICE_SELECT` form (`integrated!`, ...) picks the GPU. |
| `FSR4_FG_FP8_COUNT_IGPU` (`ini:` exact name) | `0` | `1` makes `FSR4_FG_FP8_EMULATION=auto` count integrated AMD graphics too, for a machine where the game plays on them beside an RDNA 4 card. |
| `FSR4_UPGRADE`, `FSR4_MODEL`, `PROTON_FSR4_MODEL`, `MLFG_UPGRADE`, `FSR_WATERMARK`, `FSR_FG_WATERMARK` (`ini:` exact names) | unset | FSR 4 / MLFG driver & overlay switches (`FSR4_MODEL` / `PROTON_FSR4_MODEL`: `fp8`, `int8`, `int8_lite`, `int8_rdna2`). |
| `D3DCOMPILER_47` (`ini: d3dcompiler_47`) | auto (`bin/`, beside `larp.exe`, `deps/`) | Explicit path to native 64-bit `d3dcompiler_47.dll` (aborts if invalid). |
| `LARP_EXE` (`ini: larp_exe`) | auto (`bin/`, `target/.../release/`) | Explicit `larp.exe` path (skips stale-build check). |
| `LARP_SRC` *(env only)* | `.` or `./src` | Source checkout used for `--rebuild` and stale-build comparison. |
| `LARP_NO_NETNS` (`ini: no_netns`, `LARP_NO_NETNS`) | `0` | `1` disables `unshare -rn` network namespace isolation (troubleshooting only). |
| `__GL_SHADER_DISK_CACHE`, `__GL_SHADER_DISK_CACHE_PATH`, `__GL_SHADER_DISK_CACHE_SIZE`, `__GL_SHADER_DISK_CACHE_FORMAT_COMPATIBILITY` *(env only)* | `1`, `cache/nvidia`, `34359738368` (32 GiB), `0` | The NVIDIA driver's shader cache, the counterpart of `cache/mesa`. When larp's own pipeline blobs are passed over but the shader code is unchanged (a new vkd3d-proton build), it spares an NVIDIA card a full recompile, which the driver's default ~1 GB cache cannot hold. `FORMAT_COMPATIBILITY=0` keeps the driver's current file format: with a cache path set it otherwise writes an older one that cannot index past 4 GiB. Ignored by other drivers. |
| `LARP_KEEP_STEAM_MESA_CACHE` *(env only)* | `0` | When launched from Steam, `1` preserves Steam's `MESA_SHADER_CACHE_DIR` / `MESA_SHADER_CACHE_MAX_SIZE` instead of `cache/mesa` (`32G`). |
| `SDL_JOYSTICK_DISABLE_UDEV` (`ini: SDL_JOYSTICK_DISABLE_UDEV`) | `1` (in netns) | Watches `/dev/input` so hotplugged/woken pads work inside `unshare -rn`. |
| `WINEFSYNC` (`ini: WINEFSYNC`) | `1` | Enable/disable Wine fsync. |
| `WINEDEBUG` (`ini: WINEDEBUG`) | `fixme-all` | Wine debug channel filter. |
| `VK_DRIVER_FILES` (`ini: mesa_icd`, `VK_DRIVER_FILES`), `MESA_VK_DEVICE_SELECT`, `DXVK_FILTER_DEVICE_NAME`, `VKD3D_FILTER_DEVICE_NAME` | unset | GPU / Vulkan ICD selection filters. |

**Exact `options.ini` pass-through allowlist** (`launcher-options.sh`):
- **Wildcard prefixes:** `MESA_*`, `RADV_*`, `ACO_*`, `VKD3D_*`, `DXVK_*`, `DXIL_SPIRV_*`, `FSR4_*`, `PROTON_FSR4_*`, `LOW_LATENCY_LAYER_*`, `SDL_*`.
- **Exact driver/wrapper keys:** `VK_DRIVER_FILES`, `VK_ICD_FILENAMES`, `VK_LAYER_PATH`, `VK_INSTANCE_LAYERS`, `VK_LOADER_DEBUG`, `WINEDEBUG`, `WINEFSYNC`, `WINEDLLOVERRIDES`, `WINEDLLPATH`, `MANGOHUD_CONFIG`, `MANGOHUD_CONFIGFILE`, `FSR_WATERMARK`, `FSR_FG_WATERMARK`, `MLFG_UPGRADE`, `LOW_LATENCY_LAYER`, `ENABLE_VKBASALT`, `LARP_TRANSFER_STATS`.
- **Exact launcher/runtime aliases:** `game_dir`, `proton`, `console`, `frame_rate` / `larp_frame_rate`, `stream_budget`, `licenses` / `larp_licenses`, `owned_durables` / `larp_owned_durables` / `larp_owned`, `intro`, `gamemode` / `gamemoderun`, `mangohud`, `mesa_icd`, `vkd3d_dir`, `fsr_path` / `larp_fsr_path`, `anr_path` / `larp_anr_path`, `fsr4_fg`, `dlss_path` / `larp_dlss_path`, `streamline_dir` / `larp_streamline_dir`, `sdl_path` / `larp_sdl_path`, `d3dcompiler_47`, `larp_exe`, `no_netns` / `larp_no_netns`, `perf_overlay` / `larp_perf_overlay`, `vram_log` / `larp_vram_log`, `sony_pad`, `dualsense_rumble`, `haptics_gain_db`, `haptics_log`, `pad_effects_log`, `dualsense_icons`, `dualsense_icons_path`, `phone_photo_back`, `dsp_pass`, `dsp_pass_gain`, `dsp_pass_max_ir`, `dsp_phone`, `dsp_log`, `shader_opt`, `mesh_edge_flags`, `show_all_vendor_features`.

---

## 4. In-Game `F10` Menu & `settings.ini`

`F10` (or **View+Menu** on a controller) opens the 7-page settings menu (**Picture**, **Controls**, **Keys**, **DLC**, **Untested**, **HUD**, **Restart/Quit**) and writes changes immediately to `settings.ini`. Bound `LARP_*` environment variables override `settings.ini` and display as `"environment"` in the menu.

| Page | `settings.ini` Key | Choices / Default | Effect Timing | Env Override (short env alias / `ini:` key) |
|---|---|---|---|---|
| **Picture** | `resolution` | `auto`, `3840x2160`, `3840x1600`, `3440x1440`, `2560x1440`, `2560x1080`, `1920x1080`, `1664x936`, `1280x720`, or any even `WxH` in `4:3`–`32:9` up to `4096x2160` within 4K pixel budget | Next start | `LARP_RESOLUTION` (env: `RESOLUTION`) |
| **Picture** | `fov_scale` | `0.8`–`2.0` (`0.5`–`2.0` via env/file; default `1`) | Live | `LARP_FOV_SCALE` (env: `FOV_SCALE`) |
| **Picture** | `first_person` | `off` (default), `on` (experimental). Enters first person when permitted. Use Change View to leave it or cycle back, on foot or in a vehicle. Switch off to restore the normal cycle. | Live | `LARP_FIRST_PERSON` |
| **Picture** | `map_unzoom` | `1x` (stock, also used in safe mode), `1.5x`, `2x` (default), `2.5x`, `3x`, `4x`, or any custom factor `1`–`6` (optional `x`/`X`, or `off`/`stock`/`default`) in `settings.ini` or env. Extends the exterior pause map's zoom-out limit for the mouse wheel and controller triggers; below the stock floor, ordinary markers smoothly scale down (down to `0.55x`), and past 5% below the stock floor (`< 0.95x` stock zoom, reached by factors above `~1.05x`), markers with a native pip sprite switch automatically to compact pips while hovered, selected, emphasized, destination, and forced-full markers retain their native appearance. Interior maps keep their stock limit. | Live, even with the map open | `LARP_MAP_UNZOOM` (same syntax: `1`–`6` with optional `x`/`X`, `off`/`stock` for `1x`, `default` for `2x`) |
| **Picture** | `frame_rate` | `30`, `40`, `60`, `90`, `120` (paced on a reported 120 Hz mode) | Live | `LARP_FRAME_RATE` (env/ini: `FRAME_RATE` / `frame_rate`) |
| **Picture** | `upscaler` | `off`, `dlss` (NVIDIA cards only), `fsr`, `xess` (Intel XeSS super resolution from `bin/xess/libxess.dll`. On initialization failure the fallback order is FSR, DLSS, then the title’s renderer); also `0`–`3` in the variable (default: DLSS if available, else FSR) | Frame reset | `LARP_UPSCALER` (env: `UPSCALER`) |
| **Picture** | `upscaler_mode` | `native` (`1.0`), `quality` (`0.667`), `balanced` (`0.58`), `performance` (`0.5`), `ultra performance` (`0.333`). Default is resolution-aware: `quality` (`0.667`) when output height `< 2160` (e.g. 1440p/1080p), and `performance` (`0.5`) at `4K` (`>= 2160`) | Frame reset | `LARP_UPSCALER_SCALE` (mode name, any case, or `0.33`–`1.0`) |
| **Picture** | `ray_reconstruction` | `off` (default), `on` (requires DLSS upscaling, NVIDIA RTX and `nvngx_dlssd.dll`) | Live | `LARP_RR` |
| **Picture** | `rr_denoiser_bypass` | `on` (default when Ray Reconstruction is active), `off`. Skips redundant console reflection/shadow spatial denoisers (10 one-tap compute PSOs when started with DLSS Ray Reconstruction on) and live opaque reflection bilateral blur (`0x358df90`/`0x6b4e030`) while DLSS Ray Reconstruction is actively denoising; automatically restores full console denoisers when RR is off or falls back. Zero PSO/cache impact when `ray_reconstruction = off` or DLSS upscaling is off. | Live | `LARP_RR_BYPASS` |
| **Picture** | `upscaler_sharpening` | `off`, `0.1`–`1` | Live | `LARP_SHARPENING` |
| **Picture** | `fsr3_tuning` | `off` (default: AMD's own values), `stability` (steadier fine detail: velocity factor 0.5, reactiveness scale 0.333, shading change scale 0.5, accumulation per frame 0.333, least disocclusion accumulation 0), `motion` (fewer trails behind what moves: 1, 0.666, 1, 0.166, 0); also `0`–`2` in the variable. FSR 3.1's five tuning values, sent to the title's upscaler before its next dispatch, only while FSR 3.1 runs (the velocity factor from 3.1.1, the rest from 3.1.4): FSR 4 and FSR 2 are sent nothing, and the F10 status line then says it is not in effect and which FSR runs (`LARP_FSR_VERSION=3.1` runs FSR 3.1 on an FSR 4 card). The reactiveness scale only matters when the title passes a reactive mask, which it does not by default. | Live | `LARP_FSR3_TUNING` |
| **Picture** | `frame_generation` | `off`, `2x`, `3x`, `4x` (requires DLSS, FSR or XeSS upscaling. F10 offers up to what the running generator makes: FSR `2x`, XeSS what the SDK offers on the card, DLSS and ANR what their providers report; a saved or `LARP_FRAME_GENERATION` value above it is kept and shown with what it gives, e.g. `4x (2x here)`) | Live | `LARP_FRAME_GENERATION` |
| **Picture** | `frame_generator` | `dlss` (NVIDIA cards only), `fsr`, `anr` (Apex Neural Rendering, installed by hand, see `LARP_ANR_PATH`), `xess` (Intel XeSS from `bin/xess/`. it presents through its own swap chain, so a switch to or from it is for the next start: F10 saves it to `settings.ini` and shows it with `(next start)`, the running generator goes on at the same count, and the F10 status line names it; not beside `FSR_FG_PROXY=1`, and Streamline is left out of a run that starts with it); also `1`–`4` in the variable | Live (to or from `xess`: next start) | `LARP_FRAME_GENERATOR` |
| **Picture** | `reflex` | `off`, `on`, `boost` (NVIDIA cards only; automatically held at least `on` while DLSS frame generation runs) | Live | `LARP_REFLEX` |
| **Picture** | `texture_detail` | `full`, `1 level down`, `2 levels down` | Live | `LARP_TEXTURE_DETAIL` |
| **Picture** | `reflection_stability` | `on` (experimental default), `off` (stock, also used in safe mode). Gives nearby samples more weight in the opaque reflection filter on all GPUs. Shimmer can increase or decrease, and fine details may soften or leave trails. Water, GI and shadows are unchanged. The two variants use separate cache entries. | Next start | — |
| **Picture** | `rt_reflection_resolution` | `title` (default, passthrough with no row copy or reflection-target change), `full` (`1x` internal render size), `half` (`1/2x` internal render size). Overrides the stochastic RT reflection resolution shift (opaque, alpha/glass, water) independently of `global_illumination_quality` without inflating Screen-Probe RTGI or Irradiance Cache tiers; zero shader-cache churn. | Frame reset | `LARP_RT_REFLECTION_RESOLUTION` (`title`/`0`, `full`/`1`, `half`/`2`) |
| **Picture** | `hdr` | `off`, `on`, `auto` | Next start | `LARP_HDR` (env: `HDR`) |
| **Picture** | `hdr_tonemapper` | `title` (default), `psychov` (experimental scene LUT replacement) | Live | `LARP_HDR_TONEMAP` (env: `HDR_TONEMAP`) |
| **Picture** | `hdr_peak` | `400`–`10000` nits (default `1000`; `100`–`10000` via env) | Live | `LARP_HDR_PEAK` (env: `HDR_PEAK`) |
| **Picture** | `hdr_paper_white` | `80`–`500` nits (default `203`; `80`–`1000` via env) | Live | `LARP_HDR_PAPER_WHITE` (env: `HDR_PAPER_WHITE`) |
| **Picture** | `taa` | `0` off, `1` or `2` on. Leave at default for the title’s TAA with its own renderer and no extra TAA with DLSS, FSR or XeSS. | Next start | — |
| **Picture** | `vignette` | `on` (default, mask `0`), `off` (`3`), `scene off` (`1`), `final off` (`2`). The mask selects effects to remove. Requires the matching final composite replacement shader. | Live | `LARP_VIGNETTE` |
| **Picture** | `heat_haze` | `on` (default, `0`) keeps the title's heat shimmer. `off` (`1`) skips mask generation on the supported build and keeps scene diffusion. `enhanced` (`2`) adds directional turbulence, foreground depth checks and subtle colour dispersion. Enhanced mode requires the matching compute replacements (1M or 2M view heap) and Wave32. | Live | `LARP_HEAT_HAZE` |
| **Picture** | `scaling_mode`, `motion_blur`, `motion_blur_limit`, `motion_blur_scale`, `gamma`, `sync_interval` | Title graphics fields (see `settings.ini` comments; `scaling_mode` supports sub-native `1/2` through `29/30`, native `1/1`, and supersampling `5/4`–`5/2` at higher GPU/VRAM load) | Live / Reset | — |
| **Picture** | `speaker_gain` | `0 dB`–`24 dB` (default `10 dB`, DualSense USB speaker) | Live | `LARP_SPEAKER_GAIN_DB` (env: `SPEAKER_GAIN_DB`) |
| **HUD** | `hud_mode` | `off` (default), `compact`, `standard`, `full`. Selects the current and startup mode. | Live | `LARP_PERF_OVERLAY` |
| **HUD** | `hud_layout` | `split` (default), `slim`, `pacing`, `threads`, `ribbon`, `combined` in Full mode | Live | — |
| **HUD** | `hud_scale` | `50%` through `200%` in steps of 12.5 percentage points, default `100%`. Shrinks to fit. | Live | `LARP_PERF_OVERLAY_SCALE` |
| **HUD** | `hud_transparency` | `0%`, `5%`, `10%` (default), `15%`, `20%`, `25%`, `30%`, `40%`, `50%`. Fades the panel and both edge bars while keeping text solid. | Live | — |
| **HUD** | `hud_cycle_count` | `1`–`8` (default `8`). Off always follows the last view. | Live | — |
| **HUD** | `hud_slot_1` … `hud_slot_8` | Each selects `compact`, `standard`, `split`, `slim`, `pacing`, `threads`, `ribbon` or `combined`. This is also the default order. | Live | — |
| **Controls** | `input_method` | `auto` (default), `controller` (keyboard and mouse ignored, cursor left free), `mouse and keyboard` (controllers ignored; no rumble, DualSense trigger effects or haptics); the F10 menu, F9 and Alt+Enter work with any | Live | `LARP_INPUT_METHOD` (env: `INPUT_METHOD`; `auto`, `controller`, `keyboard`) |
| **Controls** | `mouse_sensitivity` | `0.0005`–`0.008` rad/count (default `0.0015`) | Live | `LARP_MOUSE_SENS` (env: `MOUSE_SENS`) |
| **Controls** | `mouse_invert_y` | `off`, `on` | Live | `LARP_MOUSE_INVERT_Y` (env: `MOUSE_INVERT_Y`) |
| **Controls** | `mouse_aim_assist` | `off` (default: while the mouse aims, the game targets as in Free Aim with no aim assist; your own targeting setting stays as it is and holds again when a controller aims), `on` (the controller aim assist for the mouse too) | Live | `LARP_MOUSE_AIM_ASSIST` |
| **Controls** | `wheel_sensitivity` | `0.004`–`0.024` step/count (default `0.008`) | Live | `LARP_WHEEL_SENS` (env: `WHEEL_SENS`) |
| **Controls** | `vehicle_auto_centre` | `auto` (default), `off`, `on` | Live | `LARP_VEHICLE_AUTO_CENTRE` (env: `VEHICLE_AUTO_CENTRE`) |
| **Controls** | `prompts` | `auto` (live swap), `xbox`, `playstation`, `keys` | Live | `LARP_PROMPTS` (env: `PROMPTS`) |
| **Bindings** | `bindings.ini` | Interactive keyboard/mouse rebinding (auto-reloaded live) | Live | `LARP_BINDINGS` (env: `BINDINGS`) |
| **DLC** | Offline durable allowlist entries | `default` (follows launcher), `off`, `on` | Next start | `LARP_OWNED_DURABLES` (env/ini: `licenses`, `owned_durables`) |
| **Untested** | 89 additional engine graphics/LOD/shadow/water/RT/AI/physics fields (including `bvh_quality`: `low`, `medium`, `high`, `ultra`, `ultra+` for level-4 full-detail RT meshes, `hair_quality`, `terrain_quality`, `sharpen_enabled`, `ai_timeslicing`, `physics_quality`, `ambient_lighting_quality`, `particle_lighting_quality`, `volumetrics_raymarch_quality`, plus live frame-reset support for `bvh_quality` and RT shadow/hair/water reset-only fields) | Listed with inline comments in generated `settings.ini` | Live / Reset / Next start | — |

**One GPU maker's features.** DLSS upscaling, Ray Reconstruction, DLSS frame generation and Reflex need an NVIDIA card; on any other card they are not in the F10 menu at all (XeSS, FSR and ANR run on any card and are always listed). The card is the adapter the game's device was made on, by its PCI vendor ID (not by which driver DLLs are in the prefix). A value for such a feature in `settings.ini` (or its `LARP_*` variable) is not used on another maker's card: the option goes to its default for that run, with one `settings` line in the log, and the file keeps the value. `LARP_SHOW_ALL_VENDOR_FEATURES=1` (env/ini: `SHOW_ALL_VENDOR_FEATURES` / `show_all_vendor_features`) lists and uses every maker's features on any card.

---

### Performance HUD

The **HUD** tab saves these options in `[hud]`. **F9** visits the configured slots in order and then hides the HUD. A single slot gives an on/off toggle. Reducing the count hides the remaining slot editors and retains their values. If the startup view is absent from the list, the next tap selects slot 1. Cycling never changes the saved startup view. **Combined** includes the Pacing graphs and statistics, the Threads histories and logical CPU load, hardware and memory. Hold **F9** and use **+** or **−** to change the scale temporarily. In Compact, use **F9 + arrows** to align the bar along the top or bottom edge. In Standard and Full the arrows move the card between corners. The bar keeps its position. Set transparency to **0%** to use an opaque copy. An unavailable blend pipeline also uses the opaque copy.

The main graph covers six seconds of rendered frame intervals. Each interval contributes once to P50, P95, P99 and maximum. The dashed line marks 16.7 ms. The lows use a separate 60-second history. Pacing shows the gaps between successful local Present returns and time spent in Present. With local frame generation it also reports pacer wake delays, late frames and drops. Two traces show the shortest and longest gaps in each time bin. This measures host timing. Display scanout and proxy-generated output intervals are unavailable. A tilde marks an estimated output rate or GPU time.

Game, Render and Submit show each sampled thread's CPU time per rendered frame. Their work can overlap. Threads also shows system activity on up to 32 logical CPUs. Missing samples appear as dashes. On Wine the HUD reads available Linux hardware counters once a second while visible. CPU MHz averages available logical CPU clocks. In Hardware, Load shows system-wide CPU utilization and estimates GPU activity from queue idle time. Power shows watts, and % of limit compares that reading with the reported power cap. A dash means the sensor or limit is unavailable. Compact keeps utilization beside each device and the power percentage in parentheses after watts.

## 5. Runtime `LARP_*` Environment Variables

### Core, Paths & Caching

| Variable | Default | Purpose |
|---|---|---|
| `LARP_GAME_DIR` | unset | Default path for CLI subcommands (`census`, `shader-info`, `translate`, `config`). |
| `LARP_CACHE_DIR` | `%LOCALAPPDATA%\larp\cache` (launcher: `./cache`) | Root for shader, pipeline, image, and DirectStorage caches. |
| `LARP_DATA_DIR` | `%LOCALAPPDATA%\larp\data` (launcher: `./data`) | Persistent saves, `settings.ini`, `bindings.ini`. |
| `LARP_LOG` | `info` | `tracing_subscriber` log filter (falls back to `RUST_LOG`; e.g. `larp_gpu=debug,info`). |
| `LARP_CACHE_GC` (env: `CACHE_GC`) | on | Set `0` to disable automatic post-warmup pruning of stale shader and pipeline caches (>7 days unused / >8 GiB unseen blobs). |
| `LARP_SAMPLER_PIN` | On under Wine/Proton on NVIDIA | Reserve driver slots for static samplers in a fixed order before pipeline compilation. The background writer saves up to 512 states that remain static after sampler-table selection in `cache/pipelines/sampler-pin.bin`. Later runs pin the first 256 states in sorted order with one never-dispatched compute pipeline each to improve driver cache reuse in descriptor-heap mode. New states take effect on the next launch and may shift the order. Set `0`/`off` to disable or `1`/`on` to force on. |
| `LARP_WARM_MANIFEST` | `1` (on) | Persist a validated `warm-manifest-v1.bin` mapping title pipeline keys to cached PSO blob hashes so warm launches can skip unrequested graphics and mesh pipelines. Validation includes replacement files, effective per-shader rules and constant-buffer variants. Set `0`/`off` to disable, or `verify` to rebuild descriptions and check cached blobs on manifest hits. |
| `LARP_DSTORAGE_CACHE_GB` | `256` | Cap size (in GB) of the decoded DirectStorage cache under `cache/dstorage`. |
| `LARP_DSTORAGE_CACHE_CHECK` | `0` | Set `1` in diagnostics builds to verify persistent BCPack DirectStorage cache reads against live decompression. |
| `LARP_DSTORAGE_INFLATE_CACHE_MB` | `128` | Limit the 16-shard in-memory cache for file-backed zlib chunks to this many MiB (maximum `1024`). Set `0` to disable it. |
| `LARP_DSTORAGE_BUDGET` | unset (off) | Limit new DirectStorage reads to this concurrency while the GPU submit thread is busy. Active reads finish normally. Idle periods allow all workers to run. Set `0` to disable the limit. |
| `LARP_BCPACK_OLD_BC7` | `0` | Set `1` to decode BC7 dictionary blocks the old (wrong) way, for A/B comparison. Kept apart in the decoded-texture cache. |
| `LARP_CORES` | `fast` | CPU thread placement mode: `fast` (default: binds title and frame threads to the primary V-Cache / fast CCD or P-cores, isolates symmetric multi-CCD CPUs with ≥6 physical cores per L3 domain to one CCD, offloads heavy background workers — pipeline compiles, cache writers/GC, DirectStorage, XMA — to the secondary domain, and widens D3D12 device/queue creation so Proton driver threads are not pinned to CCD0; no-op on single-CCD CPUs), `title`, or `free` (unbound). |
| `LARP_SUBRENDER_WORKERS` | auto (host max, `6`–`8`, capped to primary CCD physical cores when bound or available physical cores when unbound, minimum `5`) | Number of command-list recording worker threads (`5` up to the host maximum of `6`–`8`; `5` leaves the title's default unchanged; explicit values override the automatic physical-core cap). |
| `LARP_WEATHER_FIX` | on | Set `0` to turn off the dynamic weather fixes (stuck or rapidly switching weather after missions). |
| `LARP_WEATHER_LOG` | `0` | Set `1` to log the weather state at info level: a line whenever it changes (the types shown, forced or frozen weather, timed changes, holds, season, mission, wetness overrides) and a report every 60 s with the game time, what the schedule says, when its current slot ends in game and real minutes, and measured rain and wetness. Forecast names and sky preset hashes come from the loaded weather catalog where available. A gap of 5 s in schedule updates is reported separately from a clock that stays still while updates continue. Also lists what the weather fixes do. Works with `LARP_WEATHER_FIX=0` too. |
| `LARP_WEATHER_SPEED` | `1` | Debug the free-roam weather sequence at 1–240 times game-clock speed (integer). Requires weather fixes. Only the displayed weather blend uses the preview. The world clock, saved time offsets and forecast queries keep their ordinary timeline. Preview reports every two seconds and stops advancing on pause. Use a disposable test session since gameplay can react to the displayed weather. |
| `LARP_WEATHER_START` | unset | Optional preview start in zero-based calendar days and 24-hour time, e.g. `33@05:30`. A load, season change or large clock jump restarts the preview. Mission, preset, override and timed weather take precedence and pause the preview. For a sky comparison start in a dry slot and check the sky trial applied in the log. An out-of-range day leaves the schedule unchanged. Remove both preview settings and restart to return to normal. |
| `LARP_WEATHER_RAIN_SKY` | `0` | Set `1` with weather fixes on to test matching base skies for seasonal #60 Drizzle and #61 Shower. Applied only while both are inactive in free roam. The two references stay changed in the loaded catalog until restart, including subsequent scripted use of those types. Leaves rain intensity, wetness and schedule alone. |
| `LARP_WEATHER_COVERAGE` | off | Experimental rain visibility test with weather fixes on. Use `observe` with `LARP_WEATHER_LOG=1` to sample the weather upload before and after the hook. Use `boost` to send the square root of partial coverage on a private GPU upload copy during free-roam #60 Drizzle or #61 Shower blends. The title's rain level, wetness, clock and save data are unchanged. Visual parity is unverified. Restart without the option to disable. |
| `LARP_WEATHER_SEASON_SYNC` | `0` | Set `1` to move a save's weather season forward to match story progress. The next save keeps the new season. |

### Display, GPU, Upscaling & Shaders

| Variable | Default | Purpose |
|---|---|---|
| `LARP_BOOT_SCREEN` | auto (on with `-skipToIIS`, off with `INTRO=1`) | Full-screen After Sunset boot/pipeline-progress splash screen on `Canvas` (`#110A22`), displaying `Preparing graphics`, `Building pipelines`, `Finishing`, and `Ready` stages (`1` forces on, `0` disables and uses the compact top progress strip). Dismisses immediately on the first fresh continue button/key press. While active, `F9`, `F10`, and `View+Menu` shortcuts (including staggered presses and releases) are suppressed through release so they never dismiss `Ready` or leak into gameplay. |
| `LARP_PERF_OVERLAY` (ini: `perf_overlay`) | `0` | Accepts `0`, `1` (compact), `compact`, `standard` or `full`. Overrides the HUD startup preference. |
| `LARP_PERF_OVERLAY_SCALE` | `1` | Scale multiplier or percentage, such as `1.25` or `125%`. |
| `LARP_PERF_LOWS` (ini: `LARP_PERF_LOWS`) | `1` | Set `0` to hide the `F9` panel's 1% low, 0.1% low and longest rows. |
| `LARP_HDR_UI_WHITE` (env: `HDR_UI_WHITE`) | paper white | Brightness of SDR UI planes and layer overlays in nits (`80`–`1000`, HDR10 only; no `F10` row). |
| `LARP_DLSS_PATH` (env/ini: `DLSS_PATH` / `dlss_path`) | `bin/dlss` (Linux) / `dlss\` beside `larp.exe` (Windows) | Folder containing `nvngx_dlss.dll` (and optional `nvngx_dlssd.dll`). |
| `LARP_DLSS_PRESET` | `M` | DLSS render preset letter or number. |
| `LARP_DLSS_JITTER` | default | Set `negate` to invert DLSS jitter sign. |
| `LARP_DLSS_LOG` | `0` | Set `1` to enable verbose NVIDIA NGX/DLSS logging. |
| `LARP_RR` | `0` | Set `1` to enable Ray Reconstruction with DLSS upscaling on NVIDIA RTX. Install `nvngx_dlssd.dll` in `bin/dlss` or `bin/streamline`. Frames without G-buffer guides or HDR input use DLSS Super Resolution. |
| `LARP_RR_PRESET` | `F` | DLSS Ray Reconstruction render preset letter (`default`, `A`–`G`, `J`–`M`). |
| `LARP_RR_GBUFFER` | built-in | Override G-buffer capture spec (`pass:...,albedo:...,specular:...,normals:...,roughness:...`) or `none` to disable detection. |
| `LARP_RR_CAMERA` | `1` | Set `0` to omit camera matrices from DLSS Ray Reconstruction. |
| `LARP_RR_TRANSLATION` | `1` | Set `0` to zero camera translation in `WorldToViewMatrix`. |
| `LARP_RR_HIT` | `1` | Set `0` to omit the specular hit-distance guide. |
| `LARP_RR_BYPASS` | `1` when RR is on (`0` when RR is off) | Controls `rr_denoiser_bypass`: binds runtime-switched one-tap spatial denoiser bypasses (`shader-replace/rr_bypass/`) for the ten supported compute denoisers — six local shadowmask shaders (standard, LDS, and Poisson), all three directional-shadow passes (single-pass `3e55d5ea47dbcfb1`, separable X `c256ba4a5ae07ebe`, and separable Y `58eaf4a171102e0a`, preserving the logical 64-lane `t368`/`u31` tile-state RMW on single-pass and Y), and the standard opaque specular reflection spatial filter (`63381c3250b287fa`, preserving its `u31`/`u32` contracts and 8-neighbor metadata repair) — plus skips the three opaque (`ch == 0`) post-temporal reflection bilateral-blur passes via the byte-checked `0x358df90`/`0x6b4e030` detour while DLSS Ray Reconstruction is actively denoising in steady state. The two Poisson bypasses also require the repository's matching linear-visibility primary replacements to be active (verified against `<hash>.compute.primary.sha256`), non-Poisson bypasses refuse unverified custom primaries, and bypasses are skipped on any program with an active `LARP_SHADER_AB` second version. Readiness is keyed to the last steady-state RR frame and reset generation, expiring automatically across skipped frames, resets, context transitions, or failed dispatches (restoring full console denoisers and `option_38` on the next frame). When `0` (or when `ray_reconstruction = off` or DLSS upscaling is off without explicit `LARP_RR_BYPASS=1`), no bypass shaders are loaded, no bypass PSOs are compiled, and the shader cache is unchanged. |
| `LARP_RR_PROBE` | `0` | Record observed `OMSetRenderTargets` G-buffer bindings for up to 10,000 frames. Set `1` for 120 frames or a larger number for that many frames. |
| `LARP_RR_PROBE_DIR` | temp dir | Output directory outside the repository for `LARP_RR_PROBE` reports. |
| `LARP_DLSS_KEEP_SR` | `1` | Keep the DLSS Super Resolution feature resident while Ray Reconstruction is active so cutscenes/fades fall back without re-creation stalls (`0`/`off` frees SR). |
| `LARP_RR_PREWARM_SR` | `1` | With `LARP_DLSS_KEEP_SR` on, pre-warm DLSS-SR if the first dispatch uses Ray Reconstruction and the VRAM budget is at least 10 GiB with 2 GiB free. |
| `LARP_STREAMLINE_DIR` (env/ini: `STREAMLINE_DIR` / `streamline_dir`) | `bin/streamline` (Linux) / `streamline\` beside `larp.exe` (Windows) | Folder containing NVIDIA Streamline DLLs (`sl.interposer.dll`, `sl.common.dll`, `sl.dlss_g.dll`, `sl.reflex.dll`, `sl.pcl.dll`, `nvngx_dlssd.dll`, `nvngx_dlssg.dll`). |
| `LARP_FSR_PATH` (env/ini: `FSR_PATH` / `fsr_path`) | `bin/fsr` (Linux) / `fsr\` beside `larp.exe` (Windows) | Folder containing 64-bit FidelityFX DX12 DLLs (`amd_fidelityfx_loader_dx12.dll`, `..._upscaler_dx12.dll`, `..._framegeneration_dx12.dll`). |
| `LARP_ANR_PATH` (env/ini: `ANR_PATH` / `anr_path`) | `bin/anr/dlssg` (else `anr\dlssg` beside `larp.exe`) | Folder of Apex Neural Rendering's frame generation provider: the `dlssg` folder of the official `anr-fg-V.B20-addon.zip`, copied unchanged (`nvngx_dlssg.dll` with its `nr_fg.ini` and model folders). Never downloaded or bundled; see the Linux guide. Used only with `frame_generator = anr`. |
| `LARP_FSR_VERSION` | newest | The FSR upscaler the title's context is made on, of those AMD's runtime offers on the card: a version in whole numbers (`3.1`, `3.1.6`, `4`, `2`: the first listed of it), or a provider's id as `id:<hex>` (two upscalers are named `4.1.2` on an FSR 4 card). The log's `FidelityFX loader ...; upscaler versions ...` line lists what is offered, each with its id, and the `FSR: the title's upscaler context made` line says what runs. One that is not offered, not understood or refused by the runtime leaves the newest, with one line in the log. No `F10` row. |
| `LARP_FSR_FG_VERSION` | newest | The FSR frame generation a context is made on, of those AMD's runtime offers on the card: `3.1` (FSR 3.1's frame interpolation) or `4` (FSR 4's), any version in whole numbers, or a provider's id as `id:<hex>`, as for `LARP_FSR_VERSION`. The log's `FidelityFX loader ...; frame generation versions ...` line lists what is offered, and the `FSR frame generation: context made` line says what runs. One that is not offered or not understood leaves the newest, with one line in the log; one the runtime refuses is tried again at each making, before the versions it falls back to. Read once, at the start. No `F10` row. |
| `LARP_FSR_DEBUG` | unset | FSR's debug marks, a comma list, read once at the start. Of FSR frame generation: `tear` (tear lines), `reset` (reset indicators), `view` (its debug view), `pacing` (pacing lines; only under `LARP_FSR_FG_PROXY=1`, AMD's swap chain draws them). Of the FSR upscaler: `upscaler` (its debug view, drawn over the upscaled picture; the context is made for it, and on FSR 4.0.2 and newer a sharpening of 0.01 is asked where `upscaler_sharpening` is off, since those crash in the view without sharpening). Words that name no mark are named in one log line and left out. For diagnosis: the marks are drawn into the picture. |
| `LARP_FRAME_PHASES` | `0` | Set `1` to read the matched title’s frame trace and tag sync, recording and fence polls. Reports mean/maximum microseconds and sample counts every five seconds. With `LARP_HITCH_MS` also emits per-hitch phases one title present later, keyed by frame. Game, render and submit tracks overlap. Missing markers are omitted. `presentx_us` covers the title call through its return marker, while the hitch line’s `present_us` ends at the earlier host meter sample. Adds diagnostic overhead. |
| `LARP_HITCH_MS` | `0` | Set a positive whole number of milliseconds (e.g. `40`) to log slow title Present intervals and all forced cleanup waits. Up to eight slow intervals per second. Includes Present, queue, submit, memory, copy, pipeline and cleanup counters. Threads and nested waits overlap. Generated pictures and physical scanout are separate. Every 60 seconds (or 65,536 intervals), a summary includes all title frames before rate limiting, average FPS, slowest 1% and 0.1% mean times converted to FPS, longest interval and slow counts overlapping pipeline work or forced cleanup. Detailed lines distinguish pipeline loads from compiles. The summary combines them with queue and translation activity. Includes loading and menus. |
| `LARP_SWEEP_GAP` | `0` | With `LARP_SWEEP_SETTLE=0`, try cleanup up to 500 ms early when both host queues have signalled their submitted work. Always waits for relay completion. A CPU wait remains possible. Does not extend either deadline. |
| `LARP_SWEEP_SETTLE` | `incremental` | After five seconds of continuous GPU work, `incremental` reclaims finished lists, staging and placed textures without draining the queues. It trims unused card heaps and spare scratch under pressure. Idle submissions still run full cleanup. The maximum deferral is 120 seconds below target or 30 seconds at or above target with sufficient texture reserve and more than 256 MiB of budget left. A missing budget, low or unknown system RAM, or insufficient headroom restores the full wait at the next check. Idle-only resources may stay resident longer. Set `1` to restore the original five-second wait. Unrecognised values also select `1`. Set `0` to defer only while below target, up to 30 seconds. Only `0` uses `LARP_SWEEP_GAP`. Use `LARP_HITCH_MS=40` for incremental cleanup timings and fallback reasons. |
| `LARP_FSR_FG_PACING` | unset | Set `present` to test spacing local FSR 2× from the generated picture's Present call. The extra delay is capped at one quarter of an output interval and skipped for overdue pictures. With `LARP_CARD_TIMES=1`, both modes report timing for complete generated → game → generated triplets, including the mean absolute difference between the two gaps at call entry and return. Display scanout timing requires a separate capture. No effect on proxy generation, XeSS, ANR or DLSS. |
| `LARP_FSR_FG_PROXY` (env: `FSR_FG_PROXY`) | `0` | Set `1` to route FSR frame generation through AMD's swap-chain proxy. |
| `LARP_FSR_SWAPCHAIN_VERSION` (env: `FSR_SWAPCHAIN_VERSION`) | newest | Substring selector for choosing a specific FSR swap-chain provider version. |
| `LARP_PHONE_PHOTO_BACK` (env/ini: `PHONE_PHOTO_BACK` / `phone_photo_back`) | `1` | Set `0` to disable `960x536` linear RGBA8 phone-camera GPU→CPU readback. |
| `LARP_SHOW_ALL_VENDOR_FEATURES` (env/ini: `SHOW_ALL_VENDOR_FEATURES` / `show_all_vendor_features`) | `0` | Set `1` to list and use every GPU maker's features in the F10 menu on any card (by default DLSS upscaling, Ray Reconstruction, DLSS frame generation and Reflex only on an NVIDIA card). |
| `LARP_PHOTO_DIR` | `screenshots` beside the saves | Folder for photo mode's photos (the title's screenshots), saved whole as `photo_<date>_<time>_<ms>.png`; an HDR10 screen's are saved in SDR. A Windows path. The title's own photo gallery does not list them. |
| `LARP_WATER_CLEAR` | on | Set `0` to stop zeroing the water simulation's first set of targets on the card when the title makes them (the old behaviour: they start from whatever their memory held, seen as a foam ring around the player). |
| `LARP_RT_COPY_SRV` (env: `RT_COPY_SRV`) | `0` | Experimental AMD RDNA 2 (`RX 6000`) RADV workaround: read copied RT triangle positions via SRV instead of UAV (`0` also hides the RDNA 2 launcher note). |
| `LARP_BARRIER_MERGE` | `1` | Combine compatible enhanced global barriers within a single title call when both sync and access are covered. Set `0` to keep only exact duplicate removal and `FULL` collapse. This switch leaves resource-scoped RT barriers and sparse queue waits unchanged. |
| `LARP_BARRIER_PFP_SYNC` (env: `BARRIER_PFP_SYNC`) | auto (`1` on RDNA 2 + unpatched Mesa 26.3+, else `0`) | AMD RDNA 2 (`RX 6000`) Mesa 26.3+ RADV workaround: inject `SYNC_INDEX_INPUT` on DIRECT `larp-gpu` enhanced barriers (plus a trailing `SYNC_INDEX_INPUT` global barrier after layout-changing/split enhanced barriers and non-deferred narrow legacy `ResourceBarrier` calls) so RADV's `radv_stage_flush` sets `PFP_SYNC_ME`. Auto-enabled by `launch-linux.sh` when an unpatched Mesa 26.3+ RADV is active; disabled automatically on Mesa `< 26.3` or a patched/managed RADV. Set `0` to force off (and skip the RDNA 2 Mesa prompt). |
| `LARP_HEAP_SCATTER` | `off` | Fed graphics heap uploads. Unset, `0`, `off` or unknown values keep the copy queue. On the graphics queue, `copy` uses buffer copies, `1` or `hybrid` scatters records smaller than 64 KiB, and `all` scatters all eligible records. These three modes disable early sends. `async` and `async-all` use the hybrid and all policies on a dedicated compute queue. Both follow COPY scheduling. Normal uploads can overlap prior title work because the title separates frame-heap lifetimes and the feed excludes GPU-owned ranges (`cards_own`). These modes skip early sends while prior submissions are live. The serialized control `async-sync` uses hybrid scatter on the dedicated compute queue and waits for prior fence signals from both title queues, so it can issue early sends while submissions are live. Every scatter mode requires both offsets and length to be 4-byte aligned and both exclusive byte ends to be at most 4 GiB. Other records (including those crossing 4 GiB in `all` or `async-all`) and batches without tile metadata use buffer copies on the selected queue. Setup failure falls back to graphics copies for graphics modes or the normal copy queue for async modes. Under Wine, use native `d3dcompiler_47.dll` if the built-in compiler rejects structured buffers. |
| `LARP_HEAP_EARLY` | `512k` | Minimum queued bytes for an early fed-heap upload on the copy or dedicated compute queue. Set `off`, `0` or `none` to drain only at normal host submission. Use a positive byte count or append `k`/`kb` for KiB or `m`/`mb` for MiB (e.g. `4m`, `8m`). Suffixes are case-insensitive. An explicit threshold is checked again under the feed lock before draining. Unset or invalid values keep the original 512 KiB check at announcement time. Graphics-queue modes always disable early sends. |
| `LARP_NEW_TILES_AFTER_COPIES` | `1` on AMD, else `0` | Order new reserved-buffer tile mappings (`UpdateTileMappings` on the graphics queue) behind pending copy-queue writes to avoid AMD tile-copy ordering races. Set `1` or `0` to override the vendor default. |
| `RDNA2_MESA_FIX` *(env only)* | unset (prompts once per unpatched driver SHA-256 on TTY) | Non-interactive action for RDNA 2 on unpatched Mesa 26.3+ RADV: `rollback` (build or reuse per-game RADV 26.2.6 via `radv-build.sh`), `patch` (build or reuse per-game patched RADV with `patches/mesa-radv-rdna2-pfp-sync.patch`), or `ignore` (record the active `libvulkan_radeon.so` SHA-256 in `deps/radv/state` and silence future prompts for that binary). Remove `deps/radv` to return to the system driver. |
| `LARP_RT_POSITIONS_MB` | `1024` | Ray-tracing vertex positions pool virtual reservation size in MiB (`1`–`4095`; sparse by default so idle VRAM stays unchanged while giving `bvh_quality = ultra+` headroom). |
| `LARP_COLD_SKIP` | on | Skips per-page checks for unchanged 2 MiB chunks during write-watch host-copy refreshes using per-chunk journal write marks (`0`/`false`/`off`/`no` disables, `alt` alternates every 20 s for A/B testing). |
| `LARP_RT_EMPTY_TOP` | `1` | Set `0` to build the stand-in top level (traced where the title's structure is not built yet) with no instances, as before. By default it holds one instance no ray reaches: a top level of no instances hung an RDNA 2 card. |
| `LARP_RT_WHOLE` | `0` | Set `1` (`true`/`yes`/`on`) to allocate whole (non-sparse) RT buffers (useful for captures/replays); `0`/`false`/`no`/`off` keep sparse enabled. |
| `LARP_RT_KEEP_WHOLE` | on (NVIDIA under Wine) | Set `0` to compact ray-tracing structures that take updates, as on other hosts (NVIDIA Xid 109 workaround off). |
| `LARP_RT_COPY_BARRIER` | on (NVIDIA under Wine) | Set `0` to drop the barrier between the positions copies and structure builds/copies (NVIDIA Xid 109 workaround off). |
| `LARP_ALIAS_SHARE` | auto | Force `1` or `0` for host alias-pool resource sharing regardless of card VRAM. |
| `LARP_ONE_QUEUE` | `0` | Set `1` to collapse async compute onto a single D3D12 queue (fault isolation). |
| `LARP_HEAPS_EARLY` | `1` | Bind the title's descriptor heaps on the host command list immediately at `SetDescriptorHeaps` and `State::set_again` so `vkd3d-proton` meta clears/resolves/copies see heaps already bound instead of invalidating heaps. Set `0` (`off`/`false`/`no`) to defer binding until draw/dispatch. |
| `LARP_OPT_SKIP_UNTOUCHED_LISTS` | on | Set `0` to send the host side of a title command list into which nothing that runs was recorded (no draw, dispatch, copy, clear, barrier, query or bottom-of-pipe write; the part after a list's last fence write) instead of leaving it out of its submission, for A/B comparison. |
| `LARP_SKIP_SAME_UPLOADS` | on | Set `0` (or `off`) to disable skipping write-lock close uploads whose 128-bit BLAKE3 digest matches the bytes already held by an owned buffer object or taken buffer copy. |
| `LARP_ENTRY_MEMO` | on | Set `0` (or `off`) to disable per-command-list memoization of resolved descriptor-table entries by 32-byte record and class across transient tables. |
| `LARP_TRANSFER_STATS` (ini: `LARP_TRANSFER_STATS`) | `0` | Set `1` to log GPU upload/transfer statistics. |
| `LARP_TIGHT_ALIGNMENT` | `1` (when supported) | Set `0` (`off`/`false`/`no`) to disable D3D12 Tight Alignment (`D3D12_RESOURCE_FLAG_USE_TIGHT_ALIGNMENT`) for eligible non-target, single-sample placed textures in D3D12MA pools. Probed automatically via `CheckFeatureSupport(D3D12_FEATURE_D3D12_TIGHT_ALIGNMENT)` and falls back cleanly when unsupported. |
| `LARP_COMMITTED_RT_PLACED` | `0` | Opt-in (`1`/`on`/`true`/`yes`): place eligible non-pooled single-sample 2D render targets (`RGBA8`/`RGBA8_SRGB`/`BGRA8`/`RGB10A2`) at offset 0 of a right-sized dedicated `ID3D12Heap` via `CreatePlacedResource2` instead of `CreateCommittedResource3`, avoiding RTX 50-series committed render-target VRAM over-allocation. Falls back cleanly to committed creation on any unsupported or failed allocation. |
| `LARP_VRAM_LOG` (ini: `vram_log`) | `0` | Set `1` to sample adapter usage and submission counters at upscaler context creation, destruction and frame reset (`upscaler memory`). A live provider or scale change can drop unused cached mip textures before the renderer rebuilds its targets. The log shows the requested and dropped cache sizes and whether the alias pool reused an address range. Cached textures can share a heap, so dropping references may release less VRAM than the logged cache size. The regular samples continue throughout the run, every 10 s a `vram:` line of `key=value` figures in MB (`t` seconds, `frame`, `card_used` / `card_budget` as the system counts them, `shared_used` / `shared_budget`, `layer_card` the layer holds on the card with `layer_card_free` of it free in its heaps, `other_card` on the card and in no pool, `layer_pc`, `mip_kept`, `card.<pool>` per pool, `heaps=` heaps by kind), and every 30 s the layer's memory by pool in words. For following VRAM growth across a long session. |
| `LARP_BVH_FAR_SLACK` | `0` | Opt-in (`1`): push each software-emulated BVH box slab's far bound out by `2 * gamma_3` (`3.576e-7`) during `image_bvh_intersect_ray` lowering so grazing rays near axis-aligned boxes do not round out (omitted completely when `0`/unset to avoid the extra 12 FP ops per 4-box test). *(Shader-cache key.)* |
| `LARP_F16_NATIVE` | `1` (on) | Select the shorter bit-exact software conversion from `f32` to `f16` when native conversion is disabled or unsupported. Set `0` or `off` for the original emulation. Enabled and supported `LARP_NATIVE_F16` takes precedence. *(Shader-cache key.)* |
| `LARP_FLAT_WAVE_BASE` | `1` on NVIDIA, else `0` | On multi-wave 1D `WaveSize(32)` split/paired compute shaders (`[N, 1, 1]`, `N % 32 == 0`), derive each host wave's console thread base from `waveReadLaneFirst(flattenedThreadIdInGroup) & !31` instead of a 1-dword TGSM counter and entry barrier. Set `0` to force the portable TGSM counter everywhere; `1` to force flat numbering on other hosts. Single-wave groups (`<= 32` host threads) always use base `0`. *(Shader-cache key.)* |
| `LARP_HEAP_FIRST_LANE` (env: `HEAP_FIRST_LANE`) | `1` on AMD, else `0` | Scalarize non-`NonUniform` pixel-shader heap indices via `WaveReadLaneFirst`. *(Shader-cache key.)* |
| `LARP_HEAP_NONUNIFORM` (env: `HEAP_NONUNIFORM`) | `3e28ebd6128bd351` on RDNA 2 | Compute shader hashes (`default`, `on`/`1`, `off`/`0`/`none`, or comma-separated 16-hex hashes) whose non-constant heap indices get `NonUniformResourceIndex`. *(Shader-cache key.)* |
| `LARP_LDS_ONE_THREAD` | `1` | `0` turns this off. On: in a console wave64 compute program run as two host waves of 32 (a group barrier before each LDS access), an LDS write made by the one thread of the group that also made the LDS write just before it (both behind an equality compare of the thread id's x, `v0`, with a constant; only in groups of one row, X x 1 x 1) gets no barrier of its own: that thread orders its writes itself and no other thread touches LDS between them. A one-lane clear of 800 dwords (one compute program) goes from 425 barriers to 26. *(Shader-cache key.)* |
| `LARP_MESH_COUNTS` (env: `MESH_COUNTS`) | unset | `exact`: mesh shaders with `GS_ALLOC_REQ` declare the output counts they request instead of the maxima, where every loop of the program follows the barrier the counts are shared at (a lane the loop limit stops before it would hang the group). `exact:<hash>,...` those programs alone, `exact-except:<hash>,...` all but those (16 hex digits). Measured on an RTX 3070: no gain in mesh-draw time. *(Shader-cache key, per mesh program: a changed list retranslates only the programs it changes.)* |
| `LARP_MESH_EDGE_FLAGS` (env/ini: `MESH_EDGE_FLAGS` / `mesh_edge_flags`) | `0` | Set `1` to strip mesh-shader primitive edge flags before indexing. *(Shader-cache key.)* |
| `LARP_MESH_PRUNE` | `0` | Opt-in (`1`/`on`/`true`): prune whole user vertex (`OSG1`) and primitive (`PSG1`) outputs from translated mesh shaders that are absent from the linked pipeline's effective pixel shader (`ISG1`), or all user outputs when the pipeline has no pixel stage, keeping all system values (`SV_Position`, clip/cull distances, etc.), semantic indices, register rows, packed-row neighbors, and component widths intact. *(Cached in its own per-variant converter namespace; zero cache churn for unrelated shaders.)* |
| `LARP_NATIVE_F16` | on (NVIDIA only) | `0`: off (software rounding selected by `LARP_F16_NATIVE`); `1`: on also on other hosts (not yet checked there: a host conversion that rounds toward zero, or flushes half subnormals, would differ). On: console 16-bit float results are rounded by the host's own conversion to half (native 16-bit types in the translated shader) instead of in software on the bits: the same values (checked over every f32 input on an RTX 3070, both to nearest even and toward zero; a NaN's bits are made as in software); a fraction of the instructions in programs heavy on 16-bit math. Ignored, with a warning in the log, on a host without native 16-bit shader operations (`D3D12_OPTIONS4.Native16BitShaderOpsSupported`). *(Shader-cache key.)* |
| `LARP_PACKED_HALVES` | on (where the host has barycentrics) | `0`: off (the halves as two rows of 32-bit floats). Always off on a host without `SV_Barycentrics`. On: a console attribute parameter that packs two 16-bit values per dword travels from the vertex or mesh program to the pixel program as the console's own dwords in one flat 32-bit element, and the pixel program interpolates the halves itself (`SV_Barycentrics`). Halves the room those attributes take in a mesh group's outputs (on an RTX 3070 a group of 48 or more output components runs at half the rate of one of 44). No value the console computes changes; the halves are interpolated in 32-bit. Pixel programs then also leave out of their signature every attribute their console program never reads (a hand-written replacement paired with a program that packs would have to read the packed form). *(Shader-cache key.)* |
| `LARP_SHADER_OPT` (env/ini: `SHADER_OPT` / `shader_opt`) | all passes | Control translator optimization passes. *(Shader-cache key.)* |
| `LARP_SHADER_REPLACE` | `<exe>/shader-replace`, `<exe>/../shader-replace`, or `<exe>/../../shader-replace` | Override directory containing compiled `.dxil` replacement shaders (each program requires its primary 1M `.dxil`, with sibling `.2m.dxil` / `.packed.dxil` / `.packed.2m.dxil` variants selected automatically when active). |
| `LARP_SHADER_AB` | unset | Directory of `<hash>.compute.dxil` (1M view heap) and/or `<hash>.compute.2m.dxil` (2M view heap) second versions of compute programs (edits of the translation without constant buffers, which these programs then keep): each that binds the same resources and runs groups of the same size as the translation (else left out, with a warning) is bound in about half the frames (picked by a hash of the frame number) in place of the program's own code, and `LARP_CARD_TIMES` reports it apart with ` [B]` after the name (for comparing two versions of a shader in one run). |
| `LARP_CONSTANT_BUFFERS` | off (`on`/`all`: all compute programs, and the graphics stages of `LARP_CONSTANT_BUFFERS_GRAPHICS`) | Compute programs (and graphics stages, see `LARP_CONSTANT_BUFFERS_GRAPHICS`) are translated to read their descriptor tables' constant views as constant buffers (`cbufferLoadLegacy` on root constant buffer views the layer binds) in place of raw loads through the view heap: up to 8 views a program, read at offsets fixed in its code; a view off 256 bytes in the title's graphics heap is copied into the list's scratch memory. `off` (or `0`, `none`): no program, the raw loads as before. 16-digit hashes separated by commas: those programs alone. Measured on an RTX 3070: about a tenth less card time for compute. |
| `LARP_CONSTANT_BUFFERS_AB` | unset | `1`: the programs of `LARP_CONSTANT_BUFFERS` keep their pipeline and get a second one with constant buffers, bound in about half the frames (picked by a hash of the frame number, so that work the title does every second or fourth frame falls to both) and reported apart by `LARP_CARD_TIMES` with ` [B]` after the name. `same`: the second pipeline is made like the first (the comparison's own check: both must take the same time). |
| `LARP_CONSTANT_BUFFERS_GRAPHICS` | all | Graphics stages read their descriptor tables' constant views as constant buffers as compute programs do (`LARP_CONSTANT_BUFFERS`, whose hash list applies to them too; `LARP_CONSTANT_BUFFERS_AB` then compares draws and mesh dispatches as well). Unset, `1` or `all`: mesh, vertex and pixel programs; `0`, `off` or `none`: none; else stage names separated by commas (`pixel`, `mesh,vertex`). Quad mask variants and pipelines whose sampler tables would not fit with them stay without. The first start with it on compiles every listed graphics pipeline anew, in the menu. |
| `LARP_SHADER_SAVE` | unset | Directory to dump raw `.cdxil` and translated `.dxil` shaders by hash. |
| `LARP_SHED_DXIL` | on (`1`) | Shed verified cache-backed translated DXIL bytecodes from RAM after pipeline warm-up (reloaded on demand; `0`/`off`/`false`/`no` disables). |
| `LARP_SKIP_PIPELINES` | unset | Skip pre-warming listed pipeline hashes. |
| `LARP_CULL_FIRST` | `1` (on) | Always wait in full for GPU culling-chain pipelines (depth pyramid, indirect count resets, batch/meshlet culling, visibility) and never skip them via `LARP_SKIP_PIPELINES`; set `0`/`off`/`false`/`no` to disable. |
| `LARP_WAVE_PARTS` | `1` | `0` turns this off. On: compute programs in `by_hash/wave_parts.rs` (`922e1d0ee1e19a85`, `be6ce5d849d51127`, `20b78ee12ecdb57d`, and `ce79e9eba7ae0348` — 8×16 two-wave or 16×16 four-wave sun-cascade shadow groups that share no LDS or barriers; the other 11 tiled shadow writers run as `Rule::LanePairs` in `by_hash/whole.rs`) run one console wave per host group, each dispatch once per wave of the group. Off, on a host of 32-lane waves, they run with every skip left out and all group threads walking every branch; on, the branches around their cross-lane code are taken by the console wave alone and the other skips stay. When a program emits `USER_WAVE_PART` metadata it takes no shader replacement, and no `LARP_SHADER_AB` second version (whose files must come from the same `LARP_WAVE_PARTS` value anyway). *(Shader-cache key.)* |
| `LARP_WORKER_STACK_MB` | `64` under Wine, else system default | Stack reservation size in MiB for pipeline compilation worker threads (`0` uses the system default; capped at `1024`). |
| `LARP_DXIL` | auto | Explicit path to `dxil.dll` for `larp translate --validate`. |
| `LARP_HOST_MAX_WAVE` | the card's widest | `32` or `64`: the wave width shaders are translated for, if the card runs it (else ignored with a warning). `32` on AMD uses the 32-lane forms NVIDIA uses, without capping the device; under the Linux launcher it needs `VKD3D_FORCE_WAVE32=0`, since the default cap leaves the card at 32 (so `64` is ignored). With `32`, a console wave64 program that cannot be split exactly into 32-lane waves may take an approximate form that `64` translates exactly. Also read by offline `larp translate`. *(Shader-cache key through the host wave mode.)* |
| `LARP_VIEW_LIMIT` / `LARP_EMIT_DUMP` / `LARP_WARP` | unset | Offline `larp translate` overrides (view heap cap, dump emitted DXIL, or test pipelines on WARP). |

### Input, Controllers & Audio DSP

| Variable | Default | Purpose |
|---|---|---|
| `LARP_SONY_PAD` (env/ini: `SONY_PAD` / `sony_pad`) | `1` | Set `0` to disable native direct-HID DualSense/DS4 stack on Wine (falls back to SDL3/XInput). |
| `LARP_DUALSENSE_RUMBLE` (env/ini: `DUALSENSE_RUMBLE` / `dualsense_rumble`) | `1` | Set `0` to disable HID motor rumble on DualSense (keeps pure 4-ch USB haptics) and DualShock 4. |
| `LARP_RUMBLE_GAIN` (env: `RUMBLE_GAIN`) | `1` | Sony controller motor rumble multiplier (`0.5`–`8`). |
| `LARP_HAPTICS_GAIN_DB` (env/ini: `HAPTICS_GAIN_DB` / `haptics_gain_db`) | `8.0` | DualSense 4-ch USB actuator haptics gain in dB. |
| `LARP_SPEAKER` (env: `SPEAKER`) | auto on USB | Controller-speaker routing: auto-enabled when a DualSense is on USB; `0` keeps sounds on main audio, `1` forces the route before a pad is seen. |
| `LARP_SPEAKER_GAIN_DB` (env: `SPEAKER_GAIN_DB`) | `settings.ini` (`10`) | DualSense USB speaker gain in dB. |
| `LARP_SPEAKER_SCANNER` (env: `SPEAKER_SCANNER`) | `0` | Set `1` to also copy police scanner audio to the DualSense speaker. |
| `LARP_DUALSENSE_ICONS` (env/ini: `DUALSENSE_ICONS` / `dualsense_icons`) | `auto` | PlayStation prompt/diagram assets: `auto` (dynamic), `1` (always), `0` (disabled). |
| `LARP_DUALSENSE_ICONS_PATH` (env/ini: `DUALSENSE_ICONS_PATH` / `dualsense_icons_path`) | `data/dualsense-icons` | Folder containing `platform.ttpf` and/or `platform_ps5.input_icons.gfx`. |
| `LARP_NATIVE_MOUSE` (env: `NATIVE_MOUSE`) | `1` | Set `0` to disable 1:1 raw mouse camera look (mouse buttons/wheel remain active). |
| `LARP_MOUSE_RAW_THREAD` | `0` | Set `1` (`on`/`true`/`yes`) to spawn a dedicated `HWND_MESSAGE` raw-input mouse thread (`RIDEV_INPUTSINK`) that drains `WM_INPUT` independently of the title's window pump (falls back to the title window pump on failure/timeout). |
| `LARP_MENU_MOUSE` (env: `MENU_MOUSE`) | `1` | Set `0` to disable menu/map mouse cursor integration. |
| `LARP_BINDINGS` (env: `BINDINGS`) | `data/bindings.ini` | Path to custom keyboard/mouse bindings file. |
| `LARP_BINDINGS_ONLY` (env: `BINDINGS_ONLY`) | `0` | Set `1` to disable legacy hardcoded fallback keys. |
| `LARP_SDL_PATH` (env/ini: `SDL_PATH` / `sdl_path`) | beside `larp.exe` (`bin/`) | Folder containing `SDL3.dll`. |
| `LARP_INPUT_SCRIPT` | unset | Path to a scripted input sequence replayed on pad slot 0 (testing). |
| `LARP_DSP_PASS` (env/ini: `DSP_PASS` / `dsp_pass`) | `4` | Phone-call audio DSP mode: `4` (short-IR phone streams only), `0` (off/silent), `1` (all streams), `2` (non-convolutions), `3` (all convolutions). |
| `LARP_DSP_PASS_GAIN` (env/ini: `DSP_PASS_GAIN` / `dsp_pass_gain`) | `5.0` | Phone-call DSP output gain multiplier. |
| `LARP_DSP_PASS_MAX_IR` (env/ini: `DSP_PASS_MAX_IR` / `dsp_pass_max_ir`) | `65536` | Max impulse-response length in floats passed in mode `4`. |
| `LARP_DSP_PHONE` (env/ini: `DSP_PHONE` / `dsp_phone`) | `300,3400` | Telephone band-pass filter `<low>,<high>` in Hz, or `0` for unfiltered voice. |
| `LARP_LICENSES` (env/ini: `LICENSES` / `licenses`) / `LARP_OWNED_DURABLES` (env/ini: `OWNED_DURABLES` / `owned_durables`) / `LARP_OWNED` | `none` | Offline durable allowlist entries (comma-separated; see [docs/LAUNCHER-OPTIONS.md](LAUNCHER-OPTIONS.md)). |

---

## 6. Debugging, Diagnostics & Profiling Variables

*(Options marked **`diag`** require a `--diag` / `--features diagnostics` build; **`tracy`** requires `--profile tracy --features tracy`.)*

| Variable | Purpose |
|---|---|
| `LARP_D3D12_DEBUG`, `LARP_D3D12_GBV`, `LARP_D3D12_DRED` | Enable D3D12 debug layer, GPU-based validation, and Device Removed Extended Data (DRED) program tracking. |
| `LARP_AFTERMATH`, `LARP_AFTERMATH_PATH` | Enable NVIDIA Aftermath crash dumps into `<folder>` and optionally specify the Aftermath DLL path (Windows). |
| `LARP_PIX`, `LARP_NAME_OBJECTS` | Load PIX capture libraries / attach debug names to host D3D12 objects. |
| `LARP_GPU_TIMING`, `LARP_CARD_TIMES`, `LARP_SHADER_NAMES` | Collect GPU pass timing (`diag`), sum GPU time by shader/zone (including separate XeSS, FSR or DLSS dispatch and post-dispatch zones), and map shader hashes to names from a file. |
| `LARP_HEAP_SPARES` | Empty system-memory heaps (upload, read-back, shared; 128 MiB each) kept for the next buffers instead of released (default `1`). A higher count may reduce allocation stalls at scene changes. Each kind retains up to this many empty heaps even under memory pressure. At 8 this can hold 3 GiB across all three kinds. The card's heaps always keep 1. |
| `LARP_STALL_S` | Seconds without a new frame before logging a stall report (default `20`; `0` disables). |
| `LARP_STALL_STACKS` | How many stalls of a run get every thread's stack with the first stall report (default `1`: the first stall only; `0`: none). With `LARP_STALL_S=1` raise it, or the one dump is spent at start or at a loading screen. |
| `LARP_STACKS` | Comma-separated timestamps (seconds from launch) at which to dump all thread stacks. |
| `LARP_CAPTURE`, `LARP_CAPTURE_FRAMES`, `LARP_CAPTURE_WORLD`, `LARP_CAPTURE_WORLD_EVERY`, `LARP_DUMP_TARGETS`, `LARP_DUMP_DRAW_BYTES` | **`diag`:** Frame/target capture (`F7`) into `LARP_CAPTURE` folder, count of frames, automatic world captures, and draw/target dumps. |
| `LARP_RECORD`, `LARP_RECORD_FIRST`, `LARP_RECORD_COPIES`, `LARP_RECORD_CONSTANTS`, `LARP_RECORD_CROP`, `LARP_RECORD_DEPTH`, `LARP_RECORD_FLASH`, `LARP_RECORD_TOGGLE_GB`, `LARP_RECORD_RING_MB` (`2048`), `LARP_RECORD_POOL_MB` (`1024`), `LARP_RECORD_CHUNK_MB` (`128`), `LARP_RECORD_BACKLOG_MB` (`1536`) | **`diag`:** Continuous pass recorder (`F8` toggles) for named programs, with limits on copies, constants, crop rect, depth, GB cap (default `40` GiB), and ring/pool/chunk/backlog buffer sizes in MiB. |
| `LARP_SHADER_LOOP_LIMIT`, `LARP_LOOP_REPORT` | **`diag`:** Cap/report unbounded translated shader loops. *(Shader-cache keys.)* |
| `LARP_ASK_WHY`, `LARP_ALIAS_POOL_DUMP`, `LARP_HEAP_CHECK`, `LARP_KEPT_CHECK`, `LARP_NOTE_BUFFERS`, `LARP_STREAMED_FINAL_CHECK`, `LARP_WCHEAP_FINAL_CHECK`, `LARP_WATCH_PICKS`, `LARP_WRITERS` | Deep GPU memory, view-heap, mip-level, streamed/write-combined final-range checksums, and resource-writer diagnostics. |
| `LARP_DSP_LOG` (env/ini: `DSP_LOG` / `dsp_log`), `LARP_PAD_EFFECTS_LOG` (env/ini: `PAD_EFFECTS_LOG` / `pad_effects_log`), `LARP_HAPTICS_LOG` (env/ini: `HAPTICS_LOG` / `haptics_log`) | Log audio DSP levels, controller trigger/light-bar changes, and initial USB haptics frames. |
| `LARP_TRACY_WAIT`, `LARP_TRACY_FINE` | **`tracy`:** Wait `<seconds>` for a Tracy profiler on `127.0.0.1` before running; `LARP_TRACY_FINE=1` enables fine-grained zones. |

### BCPack reference test

The ignored `larp-formats` test `bcpack::tests::reference_chunks` loads the table file named by `LARP_BCPACK_TABLES` and looks in `LARP_BCPACK_CASES` for paired `<name>.bc<n>` and `<name>.out` files. Set both paths outside the repository. Only the test reads these variables.

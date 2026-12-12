# Linux launcher options

`launch-linux.sh` reads `options.ini` itself. `start.sh` is a convenience entry
that forwards arguments to it; it does not read another environment file.
These extensions apply to the Linux launcher, not an external Windows launcher.

```
./launch-linux.sh --check-config
./start.sh --options /absolute/path/custom.ini --check-config
./start.sh
```

`--check-config` parses and validates configuration only. It does not initialize
Wine, copy runtime DLLs, request GameMode, validate GPU execution, or run the game.
Missing game/Proton paths are checked by normal startup, after configuration.

To prepare pipelines without starting the title, use `./start.sh warm --from-game`
for compute discovery plus recorded state or `./start.sh warm` for recorded state alone.
Place launcher options before `warm`. The optional `--jobs N` and `--limit N`
follow it. Close any running session using the same cache first. See
[offline pipeline preparation](OPTIONS.md#offline-pipeline-preparation).

Priority: command-line arguments (such as `--game-dir`) > inherited environment >
INI > defaults. For example `GAMEMODE=1 ./start.sh` overrides `gamemode=0`.
`FRAME_RATE` and the legacy `LARP_FRAME_RATE` environment alias remain supported.
An omitted/empty frame rate leaves the in-game setting in charge.

Keys are case-insensitive. Values preserve case except booleans, console and FSR
model names. Optional sections organize keys but do not rename them. Valid
sections: launcher, environment, mesa, proton, vkd3d, fsr, controller, overlay,
gamemode. A key must occur only once, even across sections or aliases.

Values may be unquoted or surrounded by single/double quotes. Full-line comments
start with `#` or `;`; inline comments start after whitespace outside quotes.
Quotes have no shell meaning: `$HOME`, `$(...)`, backticks and escape sequences
are not executed/expanded. Use absolute Linux paths, `~/...`, or project-relative
paths for launcher files/directories. A relative path given on the command line or
in the environment is relative to the working directory instead. Quote a value that
contains a comment marker.

## Launcher keys

| Key | Meaning |
|---|---|
| `game_dir` | Game directory containing `game_scarlett_master.exe`; fallback `game-dir.txt`. |
| `proton` | Proton root, including paths with spaces; otherwise auto-detect. |
| `console` | `series-x` (default) or `series-s`. |
| `frame_rate` | `30`, `40`, `60`, `90`, `120`, or empty for in-game settings. |
| `stream_budget` | `default` or a positive MB count. |
| `licenses` | Offline add-on licences by name: `ultimate` (Ultimate Edition Upgrade, `9PN4LLBR8RCH`) and `vice_city` (Vintage Vice City Pack, `9PLVSSH8849X`), comma-separated; empty or `none` = none. These are allowlist entries, not real entitlement checks. |
| `owned_durables` | Raw Xbox Store durable IDs, comma-separated; added to `licenses`. Empty or `none` = none. |
| `intro` | `0` skips the intro; `1` plays it. |
| `show_all_vendor_features` | `0` by default: the F10 menu lists DLSS upscaling, DLSS frame generation and Reflex only on an NVIDIA card, and a saved value for one of them goes to its default on another maker's card (one line in the log). `1` lists and uses every maker's features on any card. Same as `SHOW_ALL_VENDOR_FEATURES=1` or `LARP_SHOW_ALL_VENDOR_FEATURES=1`. |
| `gamemode` / `gamemoderun` | `0` by default; `1` wraps Wine in `gamemoderun`. |
| `mangohud` | `0` by default; `1` wraps Wine in `mangohud`. |
| `gamescope` | `0` by default; `1` runs the game in a fullscreen [gamescope](https://github.com/ValveSoftware/gamescope) window (`-S fit -f`), which keeps the picture's shape: black bars at the sides on a wider monitor (pillarbox), at the top and bottom on a taller one. `--gamescope` / `--no-gamescope` override it for one launch. |
| `gamescope_resolution` | `WxH` the game renders at inside gamescope. Default: `RESOLUTION` when that is a `WxH`, else 16:9 at the output's height (`2560x1440` on a `3440x1440` monitor). It replaces the resolution saved in the F10 menu for that launch and must be one the title accepts (even, 4:3 to 32:9, at most 4K pixels). |
| `gamescope_output` | `WxH` of the gamescope window; default the primary monitor's size (from `xrandr`). |
| `gamescope_refresh` | Refresh rate in Hz given to gamescope (`-r`); default the primary monitor's. |
| `gamescope_vrr` | `1` by default: gamescope runs with `--adaptive-sync`, so the monitor follows the game's frame rate where it and the desktop allow (on KDE, Adaptive sync set to Automatic or Always for that display). `0` turns it off. |
| `gamescope_args` | Extra gamescope arguments, split on whitespace (no quoting), e.g. `--force-grab-cursor -F fsr`. |
| `mesa_icd` | Alias for `VK_DRIVER_FILES`; selects an installed Vulkan ICD. |
| `vkd3d_dir` | Folder with x64 `d3d12.dll` and `d3d12core.dll`; default project `vkd3d-proton/`. `proton` explicitly selects the runner's stock DLLs. With `VKD3D_STRIX_HALO_UMA=1` and no other folder chosen, `vkd3d-proton-strix-halo/`. |
| `fsr_path` | Alias for `LARP_FSR_PATH`; folder of `amd_fidelityfx_loader_dx12.dll`, `amd_fidelityfx_upscaler_dx12.dll` and `amd_fidelityfx_framegeneration_dx12.dll`; default `bin/fsr/` when present. A bare `./build.sh` offers to fetch these. |
| `anr_path` | Alias for `LARP_ANR_PATH`; folder of Apex Neural Rendering's `nvngx_dlssg.dll` (the `dlssg` folder of `anr-fg-V.B20-addon.zip`, copied unchanged); default `bin/anr/dlssg/` when present. Installed by hand, never fetched; see the Linux guide. |
| `fsr4_fg` | `1` turns on FSR 4 frame generation, like `--fsr4-fg` or `FSR4_FG=1`. |
| `dlss_path` | Alias for `LARP_DLSS_PATH`; folder of the DLSS model `nvngx_dlss.dll`; default `bin/dlss/` when present. A bare `./build.sh` offers to fetch it. |
| `streamline_dir` | Alias for `LARP_STREAMLINE_DIR`: the folder with NVIDIA Streamline's files, which DLSS frame generation needs; default `bin/streamline/` when present, else `streamline/` beside larp.exe. A bare `./build.sh` offers to fetch these. |
| `sdl_path` | Alias for `LARP_SDL_PATH`; otherwise SDL is loaded beside larp.exe. |
| `d3dcompiler_47` | Path to the native x64 shader compiler DLL. |
| `larp_exe` | Alternate executable, useful for diagnostic probes. |
| `no_netns` | Alias for `LARP_NO_NETNS`; `1` disables the launcher's network namespace. |

`licenses` and `owned_durables` feed the same offline allowlist (`LARP_OWNED_DURABLES`);
`licenses` just maps the two names to their store IDs. The `DLC` page in the F10 menu
writes the two named entries to `settings.ini`; the title asks for durable licences
once, when its content starts, so a change takes effect at the next start. Restart
before loading a save that uses either add-on. An `on` or `off` saved from that page
wins over `licenses` and `owned_durables` for its add-on; `default` (or no entry)
follows them. Set `licenses=` in `options.ini` before launching to have it from the
first check.

Booleans accept `0/1`, `false/true`, `no/yes`, `off/on`. Requesting GameMode or
MangoHud with its helper absent fails before prefix setup. The wrapper order is
`gamemoderun mangohud wine` when both are on. A successful wrapper launch does
not demonstrate a performance improvement. 32-bit Wine helper processes may
also need the distribution's 32-bit GameMode/MangoHud libraries.

`./build.sh` asks before downloading the optional F10-menu files: AMD's
FidelityFX SDK into `bin/fsr/`, NVIDIA's DLSS model into `bin/dlss/`, and
NVIDIA Streamline into `bin/streamline/` and Intel XeSS into `bin/xess/`. Each prompt names the licence that
the download accepts. A declined licence is remembered in `deps/.licenses`;
later builds skip that file with a note. `--reinstall` installs the files
again, `--prompt-licenses` asks again after a decline, and the
`FSR_ACCEPT_LICENSE`, `DLSS_ACCEPT_LICENSE`, `STREAMLINE_ACCEPT_LICENSE` and `XESS_ACCEPT_LICENSE`
environment variables answer without a prompt. `build.sh --deploy` copies the
installed runtimes beside `larp.exe`. XeSS deployment includes all three DLLs and both notices.

## Driver and runtime variables

INI keys in these namespaces are exported literally to the runtime:
`MESA_*`, `RADV_*`, `ACO_*`, `VKD3D_*`, `DXVK_*`, `DXIL_SPIRV_*`, `FSR4_*`,
`PROTON_FSR4_*`, `LOW_LATENCY_LAYER_*`, and `SDL_*`.

Also accepted: `VK_DRIVER_FILES`, `VK_ICD_FILENAMES`, `VK_LAYER_PATH`,
`VK_INSTANCE_LAYERS`, `VK_LOADER_DEBUG`, `MLFG_UPGRADE`, `LOW_LATENCY_LAYER`,
`ENABLE_VKBASALT`, `MANGOHUD_CONFIG`, `MANGOHUD_CONFIGFILE`, `WINEDEBUG`,
`WINEFSYNC`, `WINEDLLOVERRIDES`, `WINEDLLPATH`.

Known model names are validated: `fp8`, `int8`, `int8_lite`, `int8_rdna2`.
Other driver flags are passed through; the driver decides whether they exist
and apply. Selecting a Mesa ICD does not build or install Mesa. This launcher
calls the selected runner's Wine binary directly: passing `PROTON_FSR4_UPGRADE`
does not run Proton's DLL downloader. Existing local FSR libraries, model and
shim must still be installed. Model selection is a request, not proof of inference.

The existing controller/DSP aliases are also accepted: `sony_pad`,
`dualsense_rumble`, `haptics_gain_db`, `haptics_log`, `pad_effects_log`,
`dualsense_icons`, `dualsense_icons_path`, `phone_photo_back`, `dsp_pass`,
`dsp_pass_gain`, `dsp_pass_max_ir`, `dsp_phone`, `dsp_log`, `shader_opt`,
`mesh_edge_flags`, `show_all_vendor_features`.

Personal `options.ini` is ignored by Git. Keep changes to the launcher/parser
in a separate commit when rebasing upstream. Do not copy a Linux launch script
without its adjacent `launcher-options.sh` helper.

When GameMode and network isolation are both enabled, `gamemode-session.sh`
keeps GameMode's registered client outside `unshare -rn` for the child's lifetime.
The helper removes only libgamemodeauto from the child's LD_PRELOAD, preserving
other preload libraries. MangoHud and Wine run inside the isolated namespace.
Keep gamemode-session.sh beside launch-linux.sh when copying the launcher.

With `gamescope=1`, gamescope is the outermost command: `gamescope ... --
gamescope-session.sh [gamemoderun gamemode-session.sh] [unshare -rn] [mangohud]
wine larp.exe`. gamescope keeps its window open until every process the game
started has ended, and Wine can leave a hung `winedevice.exe` behind after the
game exits; `gamescope-session.sh` supervises in-session title relaunches
(`XLaunchNewGame`), records the final Wine exit code so crashes are not masked
as `0`, and (when its live parent is verified to be `gamescopereaper`) gives
leftover Wine processes five seconds to end before ending them so the window
closes with the game. Keep it beside `launch-linux.sh`. The
game uses Wine's X11 driver inside gamescope's own XWayland, so `WAYLAND=1` is
ignored with a warning. For HDR, add `--hdr-enabled` to `gamescope_args` and set
`HDR=on`. `--check-config` prints the gamescope command it would run as
`GAMESCOPE_COMMAND`. `./start.sh probe` always runs outside gamescope and keeps
its own `WAYLAND` and `RESOLUTION` settings.

Quit with **Quit game** on the F10 menu's **Restart/Quit** page (Enter twice)
under gamescope. The
desktop's Alt+F4 or close button goes to gamescope's window, not the game's:
gamescope ends and takes its display with it, so the game is killed without
the clean shutdown that closing its own window runs.

## Restart and safe mode

The F10 menu's last page, **Restart/Quit**, restarts the game without going
back to the shell, or quits it. Each of its rows asks for a second Enter, and
a restart lists what it changes, in the menu's order: green for a value that
comes into use or stays, red for one that is dropped.

| Row | What it does |
| --- | --- |
| Restart | Ends the game cleanly and starts it again with the same launch options. What the menu changed stays, and a change that waits for the next start takes effect. |
| Restart as started | Puts `settings.ini` and `bindings.ini` back as they were when this run started, then restarts: every change made in the menu since then is discarded. |
| Restart in safe mode | Restarts with `--safe` (below). |
| Quit game | Ends the game cleanly, as closing its window does. |

The game leaves its request in `cache/restart-request` and ends; the launcher
then starts itself again with the arguments, folder and environment it was
started with, and reads `options.ini` anew. `--rebuild` is not repeated. Inside
gamescope the gamescope window closes and opens again. Started without the
launcher, `larp.exe` starts itself again with its own arguments, and safe mode
is not there.

`./launch-linux.sh --safe` (or `./start.sh --safe`) is safe mode, for when an
option stops the game from starting or showing a picture:

- `options.ini` is read only for `game_dir`, `proton`, `larp_exe`,
  `d3dcompiler_47`, `licenses` and `owned_durables`; a line it does not read
  cannot stop the launch.
- Option variables of the environment (`RESOLUTION`, `HDR`, `WAYLAND`,
  `MANGOHUD`, `GAMESCOPE`, every `LARP_*`, `VKD3D_*`, `MESA_*`, `RADV_*`,
  `DXVK_*`, `FSR4_*` and `SDL_*` one, and the others the launcher names) are
  cleared, but for `GAME_DIR`, `PROTON`, `LARP_EXE`, `LARP_SRC`,
  `D3DCOMPILER_47`, `LICENSES` and `OWNED_DURABLES`.
- `--fsr4-fg`, `--gamescope` and `--no-gamescope` are ignored.
- The game reads `settings.ini` but puts none of its values into the title;
  the F10 menu shows and changes them as usual, so the one at fault can be set
  right. `bindings.ini` stays in use, unless `BINDINGS` named another file.

No file is changed. The launcher says how many options it left out,
`--safe --check-config` lists them as `SAFE_MODE_NOT_USED`, and the
Restart/Quit page lists them in red. **Restart** on that page leaves safe mode.

The menu takes a pad's d-pad or left stick, A and B and the shoulders, or the
keyboard's arrows or W, A, S and D, Enter or Space, Escape, Tab and the page
keys. Every page has the same size.

`LARP_PERF_OVERLAY` (alias `perf_overlay`) accepts a boolean and shows the
layer performance panel at startup. F9 toggles it while playing.

`LARP_VRAM_LOG` (alias `vram_log`) accepts a boolean and logs the card's
memory to the play log: a `vram:` line of `key=value` figures every 10 seconds
and the layer's memory by pool every 30 (`docs/OPTIONS.md`). The `upscaler memory`
lines also sample local and shared usage and submissions around renderer resets. For following VRAM
growth over a long session; `grep 'vram:' logs/play-*.log` gives the samples.

Any `LARP_*` variable in the environment reaches the title unless the same
option's short name is set to a non-empty value in the environment (`SONY_PAD`
wins over `LARP_SONY_PAD`), or the launcher replaces it itself
(`LARP_CACHE_DIR`, `LARP_DATA_DIR`, the path variables it converts to Windows
form: `LARP_DLSS_PATH`, `LARP_STREAMLINE_DIR`, `LARP_FSR_PATH`,
`LARP_ANR_PATH`, `LARP_SDL_PATH`, `LARP_BINDINGS`, `LARP_DUALSENSE_ICONS_PATH`, plus
`LARP_DUALSENSE_ICONS`, `LARP_OWNED_DURABLES`, `LARP_FRAME_RATE` and the
internal `LARP_RELAUNCHED_FROM` / `LARP_RELAUNCH_ARGS_FILE` /
`LARP_RELAUNCH_CWD`). For example,
`LARP_LOG=debug ./launch-linux.sh` sets the title's log filter. Unmanaged path
variables (such as `LARP_AFTERMATH_PATH` or `LARP_INPUT_SCRIPT`) are passed
verbatim and must already be Windows-usable paths. `SDL_PATH`, `FSR_PATH`,
`ANR_PATH`, `DLSS_PATH` and `STREAMLINE_DIR` are read as Linux paths like their
`LARP_*` names.

`options.ini` never overrides an inherited `LARP_*` variable. For the
short-name options the launcher hands to the title as `LARP_<name>`
(`shader_opt`, `mesh_edge_flags`, `sony_pad`, `dualsense_rumble`,
`haptics_gain_db`, `haptics_log`, `pad_effects_log`, `dualsense_icons`,
`dualsense_icons_path`, `phone_photo_back`, `dsp_pass`, `dsp_pass_gain`,
`dsp_pass_max_ir`, `dsp_phone`, `dsp_log`, `show_all_vendor_features`), an inherited `LARP_<name>` counts
as the environment setting the option: it wins over `options.ini` and is
checked and normalized like the short name (`LARP_SONY_PAD=true` reaches the
title as `1`; an invalid value stops the launch). An empty one counts as set,
as for `owned_durables`: it keeps `options.ini` out and leaves the title's
default.

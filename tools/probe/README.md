# larp unified probe

`./start.sh probe <command> [args]` uses the launcher's options.ini, GE-Proton,
prefix, project vkd3d, RADV, FSR, GameMode, MangoHud and namespace settings.
It runs `bin/larp-probe.exe` rather than the game. A separate `logs/probe-*.log`
is written and the `logs/play.log` link is left unchanged. Prefix preparation
and DLL synchronization remain the same as a game launch.

Commands:

- `help` or no command: usage.
- `env`: report selected runtime settings (not all environment variables).
- `dxgi`: enumerate adapter/memory/display, create D3D12 device, queue and a
  hidden swapchain; no Present or graphics rendering.
- `wave`: query D3D12 wave capability (not an actual shader's wave size).
- `copy`: submit a 64 KiB GPU buffer roundtrip using a D3D12 DIRECT queue and
  verify bytes; it is not an SDMA or game's transfer-queue test.
- `copy-queue`: perform the same roundtrip with a D3D12 COPY queue; reports the Vulkan queue family via vkd3d-proton interop and verifies the copied bytes; does not measure game workload.
- `fsr`: compile a tiny HLSL sample and enumerate FSR providers; no inference.
- `fg [401|402] [width height]`: create/query/destroy FSR FG context; default
  401 and render size 640x368. No frame generation dispatch or presentation.
- `controller`: enumerate SDL gamepads; no motor vibration is sent.

Rebuild the combined Windows executable using `bash tools/probe/build.sh`.
It uses the six existing C probes, MinGW and files in cache/build-work/larp-probe.
From SSH without an inherited display, use
`~/.local/bin/graphical-session-run --wait /home/cachyos/larp-linux/start.sh probe wave`.
The session helper must be tested separately in the active Gamescope session.

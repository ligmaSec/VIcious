# Linux Strix Halo UMA and ML frame generation

## Frame-generation API compatibility

The frame-generation integration uses API 4.0.1. The 4.0.1 ML provider rejects
an API 4.0.2 creation request with FidelityFX return code 6 (parameter error).
The Create/Configure/PrepareV2/Dispatch layouts used here remain unchanged.
This changes the API contract, not the selected provider or upscaling model.

On a Radeon 8060S, with the same display 1920x1080, maximum render 640x368,
format and flags, requesting API 4.0.2 failed with a null context. Requesting
4.0.1 created and destroyed contexts successfully with both provider 4.0.1 *
(MLFG_UPGRADE=1) and provider 3.1.6 (MLFG_UPGRADE=0). This validates context
creation/destruction, not frame-generation image quality or inference.

## Opt-in Strix Halo UMA adaptation

The bundled vkd3d-proton DLLs do not include
patches/vkd3d-proton-strix-halo-uma.patch: a build with it has not been run
in the game yet, and the bundled DLLs are the ones every card gets. Build
vkd3d-proton with it (see the end of this section) and point the launcher at
your build to enable it:

```sh
VKD3D_DIR=/path/to/your/build VKD3D_STRIX_HALO_UMA=1 ./launch-linux.sh
```

With the bundled DLLs, VKD3D_STRIX_HALO_UMA does nothing.

It is disabled by default. Set it to 0 (or unset it) and restart to restore
normal classification. It applies only to AMD 1002:1586 reported by Vulkan as
an integrated GPU. Every heap must have a HOST_VISIBLE|HOST_COHERENT type;
for a DEVICE_LOCAL heap, that same type must also be DEVICE_LOCAL.

RADV on this system already exposes device-local, host-visible, coherent
memory. Its additional GPU-only aliases previously made the D3D12 UMA check
fail. The opt-in reports UMA and CacheCoherentUMA and treats the topology as
UMA-like, avoiding the discrete-GPU ReBAR heap/16 sub-budget. It does not
change Vulkan memory-type flags, force all resources to be mappable, enlarge
physical memory or promise better game performance.

With the switch off/on, UPLOAD, DEFAULT and READBACK buffers all created;
a 64 KiB GPU upload -> default -> readback copy matched the original bytes;
a hidden flip-discard swapchain created. The enabled path reported UMA=1,
CacheCoherentUMA=1. The ML 4.0.1 context creation/destruction probe also passed.
Long gameplay and other GPUs have not been validated for this adaptation.

To build DLLs with it, follow the build steps in README-LINUX.md ("AMD RADV
vkd3d-proton Patches") with two changes: check out vkd3d-proton v3.2 (commit
16ff748bd71a, its subprojects/dxil-spirv at 7ce4a2d2aae9) instead of the commit
the README names, and also apply patches/vkd3d-proton-strix-halo-uma.patch at
the top of the checkout. That is the build the checks above were made with.
The patch applies to the README's older commit too, but nothing here was
checked on such a build. This is an opt-in project build, not an upstream
vkd3d-proton release.

## Reuse an existing Linux DXC

build.sh can reuse DXC_DIR/bin/dxc (default deps/dxc/bin/dxc) even if manually
installed and therefore without .fetched-by-build.sh. It requires the compiler
to be executable, lib/libdxcompiler.so to exist, and --version to succeed.
The normal build still checks whether it can compile the required HLSL.

The downloader retains its pinned archive checksum and directory-ownership
checks. Reusing a local compiler neither writes a download stamp nor grants
the downloader permission to replace that directory. An explicit DXC keeps
priority; DXC_FETCH=0 can be used to prohibit downloads.

Validation: python3 tools/test-build-dxc.py (4 tests), shellcheck build.sh,
and a release build without an explicit DXC using a manual deps/dxc install.

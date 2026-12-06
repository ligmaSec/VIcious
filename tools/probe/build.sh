#!/usr/bin/env bash
set -euo pipefail
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$here"
out=cache/build-work/larp-probe
mkdir -p "$out" bin
cc=${CC_MINGW:-x86_64-w64-mingw32-gcc}
"$cc" -O2 -Dmain=probe_dxgi -c tools/dxgi-vulkan-probe.c -o "$out/dxgi.o"
"$cc" -O2 -Dmain=probe_wave -c tools/vkd3d-wave-probe.c -o "$out/wave.o"
"$cc" -O2 -Dmain=probe_controller -c tools/preflight-controller.c -o "$out/controller.o"
"$cc" -O2 -Dmain=probe_fsr -c tools/preflight-fsr.c -o "$out/fsr.o"
python3 - "$out" <<'PYINNER'
from pathlib import Path
import sys
out=Path(sys.argv[1])
s=Path('tools/uma-copy-probe.c').read_text();s=s.replace('#define main dxgi_probe_main\n#include "dxgi-vulkan-probe.c"\n#undef main', '#define COBJMACROS\n#define INITGUID\n#include <windows.h>\n#include <d3d12.h>\n#include <stdio.h>')
s=s.replace('int main(void){int rc=dxgi_probe_main();return rc?rc:roundtrip();}', 'int probe_copy(void){return roundtrip();}')
s=s.replace('static int roundtrip(void){', Path('tools/probe/queue-info.h').read_text()+'\nstatic int roundtrip(void){')
s=s.replace('if(FAILED(hr))return 11;', 'if(FAILED(hr))return 11; queue_family(d,q);')
assert 'probe_copy(void)' in s
(out/'copy.c').write_text(s)
copyq=s.replace('D3D12_COMMAND_QUEUE_DESC qd={0};','D3D12_COMMAND_QUEUE_DESC qd={0};qd.Type=D3D12_COMMAND_LIST_TYPE_COPY;')
copyq=copyq.replace('D3D12_COMMAND_LIST_TYPE_DIRECT','D3D12_COMMAND_LIST_TYPE_COPY').replace('int probe_copy(void)','int probe_copy_queue(void)')
assert 'qd.Type=D3D12_COMMAND_LIST_TYPE_COPY' in copyq and 'D3D12_COMMAND_LIST_TYPE_DIRECT' not in copyq
(out/'copy-queue.c').write_text(copyq)
s=Path('tools/fsr-fg-create-probe.c').read_text();start=s.index(' HMODULE lib=LoadLibraryExA(');end=s.index('\n',start)
s=s[:start]+' char path[32768]; const char *folder=getenv("LARP_FSR_PATH"); if(!folder || snprintf(path,sizeof(path),"%s\\\\amd_fidelityfx_loader_dx12.dll",folder)<0){puts("LARP_FSR_PATH missing");return 2;} HMODULE lib=LoadLibraryExA(path,NULL,LOAD_WITH_ALTERED_SEARCH_PATH);'+s[end:]
(out/'fg.c').write_text(s)
PYINNER
"$cc" -O2 -c "$out/copy.c" -o "$out/copy.o"
"$cc" -O2 -c "$out/copy-queue.c" -o "$out/copy-queue.o"
"$cc" -O2 -Dmain=probe_fg -c "$out/fg.c" -o "$out/fg.o"
"$cc" -O2 tools/probe/main.c "$out"/{dxgi,wave,controller,fsr,copy,copy-queue,fg}.o -o "$out/larp-probe.exe" -ld3d12 -ldxgi -ldxguid -luuid
install -m 0755 "$out/larp-probe.exe" bin/larp-probe.exe
printf 'Built %s\n' "$here/bin/larp-probe.exe"

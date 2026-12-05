/* D3D12 feature query only: no game, shaders, command lists or GPU dispatch. */
#define COBJMACROS
#define INITGUID
#include <windows.h>
#include <d3d12.h>
#include <stdio.h>
#include <stdlib.h>
int main(void) {
    ID3D12Device *device=NULL;
    HRESULT hr=D3D12CreateDevice(NULL,D3D_FEATURE_LEVEL_11_0,&IID_ID3D12Device,(void**)&device);
    if(FAILED(hr)||!device){printf("D3D12CreateDevice failed: 0x%08lx\n",(unsigned long)hr);return 1;}
    D3D12_FEATURE_DATA_D3D12_OPTIONS1 opt={0};
    hr=ID3D12Device_CheckFeatureSupport(device,D3D12_FEATURE_D3D12_OPTIONS1,&opt,sizeof(opt));
    char file[32768];const char *modules[]={"d3d12.dll","d3d12core.dll"};
    for(unsigned i=0;i<2;i++){HMODULE m=GetModuleHandleA(modules[i]);if(m&&GetModuleFileNameA(m,file,sizeof(file)))printf("Loaded %s: %s\n",modules[i],file);}
    printf("WaveOps=%d WaveLaneCountMin=%u WaveLaneCountMax=%u\n",opt.WaveOps,opt.WaveLaneCountMin,opt.WaveLaneCountMax);
    const char *v=getenv("PROBE_EXPECT_WAVE_MAX");unsigned expected=v?(unsigned)strtoul(v,NULL,10):0;
    int ok=SUCCEEDED(hr)&&opt.WaveOps&&(!expected||opt.WaveLaneCountMax==expected);
    ID3D12Device_Release(device);printf("WAVE_PROBE %s; no game executed\n",ok?"PASS":"FAIL");return ok?0:1;
}

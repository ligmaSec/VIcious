/* Preflight only: compile HLSL and enumerate FSR providers, no game or GPU dispatch. */
#define COBJMACROS
#define INITGUID
#include <windows.h>
#include <d3d12.h>
#include <d3dcompiler.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <wchar.h>
typedef struct Header { uint64_t kind; void *next; } Header;
typedef struct Versions { Header header; uint64_t effect; void *device; uint64_t *count; uint64_t *ids; const char **names; } Versions;
typedef uint32_t (*Query)(void**,Header*);
static int enumerate(Query query,ID3D12Device *device,uint64_t effect,const char *label,int require412) {
 uint64_t count=0;Versions v={{4,NULL},effect,device,&count,NULL,NULL};uint32_t rc=query(NULL,&v.header);
 printf("%s query rc=%u count=%llu\n",label,rc,(unsigned long long)count);if(rc||!count||count>64)return 1;
 uint64_t ids[64]={0};const char *names[64]={0};v.ids=ids;v.names=names;rc=query(NULL,&v.header);if(rc||count>64)return 1;int found=0;
 for(uint64_t i=0;i<count;i++){printf("  %s 0x%016llx\n",names[i]?names[i]:"?",(unsigned long long)ids[i]);if(names[i]&&strstr(names[i],"4.1.2"))found=1;}
 return require412&&!found;
}
int main(void) {
 const char *src="RWByteAddressBuffer b:register(u0);[numthreads(1,1,1)]void main(){uint4 v=b.Load4(0);uint p;b.InterlockedAdd(16,v.x,p);b.Store(20,p);}";
 HMODULE compiler=LoadLibraryExW(L"d3dcompiler_47.dll",NULL,LOAD_LIBRARY_SEARCH_SYSTEM32);
 if(!compiler){printf("native HLSL compiler load failed: %lu\n",GetLastError());return 1;}
 pD3DCompile compile=(pD3DCompile)GetProcAddress(compiler,"D3DCompile");if(!compile)return 1;
 ID3DBlob *code=NULL,*errors=NULL;HRESULT hr=compile(src,strlen(src),"preflight.hlsl",NULL,NULL,"main","cs_5_0",D3DCOMPILE_ENABLE_STRICTNESS,0,&code,&errors);
 if(errors){printf("HLSL diagnostics: %.*s\n",(int)ID3D10Blob_GetBufferSize(errors),(char*)ID3D10Blob_GetBufferPointer(errors));ID3D10Blob_Release(errors);}
 char module[32768];GetModuleFileNameA(compiler,module,sizeof(module));printf("HLSL compiler: %s\nHLSL RWByteAddressBuffer Load4/InterlockedAdd: 0x%08lx\n",module,(unsigned long)hr);
 if(FAILED(hr)||!code)return 1;printf("HLSL bytecode: %llu bytes\n",(unsigned long long)ID3D10Blob_GetBufferSize(code));ID3D10Blob_Release(code);FreeLibrary(compiler);
 wchar_t path[32768];DWORD len=GetEnvironmentVariableW(L"LARP_FSR_PATH",path,32000);if(!len||len>=32000){puts("LARP_FSR_PATH missing");return 1;}wcscat(path,L"\\amd_fidelityfx_loader_dx12.dll");
 HMODULE loader=LoadLibraryExW(path,NULL,LOAD_WITH_ALTERED_SEARCH_PATH);if(!loader){printf("FSR loader failed: %lu\n",GetLastError());return 1;}
 Query query=(Query)GetProcAddress(loader,"ffxQuery");if(!query){puts("ffxQuery missing");return 1;}
 ID3D12Device *device=NULL;hr=D3D12CreateDevice(NULL,D3D_FEATURE_LEVEL_11_0,&IID_ID3D12Device,(void**)&device);if(FAILED(hr)||!device){printf("D3D12 device failed: 0x%08lx\n",(unsigned long)hr);return 1;}
 int failed=enumerate(query,device,0x10000,"Upscaler",1);failed|=enumerate(query,device,0x20001,"Frame generation",0);
 printf("FSR4_MODEL requested: %s\n",getenv("FSR4_MODEL")?getenv("FSR4_MODEL"):"unset");
 const char *mods[]={"amdxc64.dll","amdxcffx64.dll","amd_fidelityfx_upscaler_dx12.dll","amd_fidelityfx_framegeneration_dx12.dll"};
 for(unsigned i=0;i<4;i++){HMODULE m=GetModuleHandleA(mods[i]);if(m&&GetModuleFileNameA(m,module,sizeof(module)))printf("Loaded %s: %s\n",mods[i],module);else printf("Not loaded yet: %s\n",mods[i]);}
 ID3D12Device_Release(device);FreeLibrary(loader);printf("PREFLIGHT %s; no game, model inference or GPU dispatch executed\n",failed?"FAIL":"PASS");return failed;
}

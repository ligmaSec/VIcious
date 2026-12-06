#define COBJMACROS
#define INITGUID
#include <windows.h>
#include <d3d12.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
typedef struct Header{uint64_t kind;struct Header *next;}Header;
typedef struct Backend{Header h;void *device;}Backend;
typedef struct Version{Header h;uint32_t version;}Version;
typedef struct Desc{Header h;uint32_t flags,display[2],render[2],format;}Desc;
typedef uint32_t(*Create)(void**,Header*,void*);
typedef struct Provider{Header h;uint64_t id;const char *name;}Provider;
typedef uint32_t(*Query)(void**,Header*);
typedef uint32_t(*Destroy)(void**,void*);
int main(int argc,char**argv){
 int version=argc>1?atoi(argv[1]):402;
 char path[32768];const char *folder=getenv("LARP_FSR_PATH");
 int n=folder?snprintf(path,sizeof(path),"%s\\amd_fidelityfx_loader_dx12.dll",folder):-1;
 if(n<0 || (size_t)n>=sizeof(path)){puts("LARP_FSR_PATH missing or too long");return 2;}
 HMODULE lib=LoadLibraryExA(path,NULL,LOAD_WITH_ALTERED_SEARCH_PATH);
 if(!lib){printf("loader failed %lu\n",GetLastError());return 2;}
 Create create=(Create)GetProcAddress(lib,"ffxCreateContext");Destroy destroy=(Destroy)GetProcAddress(lib,"ffxDestroyContext");
 ID3D12Device *device=NULL;HRESULT hr=D3D12CreateDevice(NULL,D3D_FEATURE_LEVEL_12_0,&IID_ID3D12Device,(void**)&device);if(FAILED(hr)){printf("device failed %lx\n",hr);return 3;}
 Backend b={{2,NULL},device};Version v={{0x2000e,&b.h},(4u<<22)|(version==401?1:2)};
 Desc d={{0x20001,version?&v.h:&b.h},8,{1920,1080},{640,368},10};
 if(argc>2){d.render[0]=atoi(argv[2]);d.render[1]=atoi(argv[3]);}
 void *context=NULL;printf("CREATE headers=%d display=%ux%u render=%ux%u format=%u flags=%x descsize=%llu\n",version,d.display[0],d.display[1],d.render[0],d.render[1],d.format,d.flags,(unsigned long long)sizeof(d));fflush(stdout);
 uint32_t rc=create(&context,&d.h,NULL);printf("CREATE result=%u handle=%p\n",rc,context);fflush(stdout);
 if(context){Provider p={{6,NULL},0,NULL};Query query=(Query)GetProcAddress(lib,"ffxQuery");uint32_t qr=query(&context,&p.h);printf("PROVIDER result=%u name=%s id=%llx\n",qr,p.name?p.name:"?",(unsigned long long)p.id);uint32_t end=destroy(&context,NULL);printf("DESTROY result=%u\n",end);}
 ID3D12Device_Release(device);return rc?1:0;
}
